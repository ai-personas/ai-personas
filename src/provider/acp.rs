//! First-class ACP persona brain driver (`AccessMode::Acp`).
//!
//! Runs strictly toolless, stateless single-turn inference over any installed
//! `StdioAcp` harness (`opencode`, `antigravity`, `gemini_cli`, `claude`, `codex`,
//! or custom `StdioAcp` agents) with `AcpPermissionPolicy::DenyAll` and
//! `mcpServers: []`, live reasoning/text streaming into Persona Studio via
//! `Cancellation`, automatic multi-harness fallback in `"auto"` mode, and
//! cryptographically honest `AttemptReceipt` / `RequestAudit` provenance.

use super::{
    attempt_error, chat_completions, digest, encoded, identifier, json_object_schema,
    public_reply, reply_progress, schema_len_and_digest, sse, AccessMode, AttemptReceipt,
    Cancellation, Clock, CompletionDisposition, DirectSettings, Failure, ImageInput,
    InputHistory, IntakeLaunchGuard, PreparedCall, ProviderError, ProviderOutput, ProviderRequest,
    RateLimitDiagnostic, ReportedTerminalStatus, RequestAudit, RetainedOutputItems,
    StreamDiagnostic, Usage,
};
use crate::fabric::{
    detect_abuse_or_tos_signal, parse_surface_kind, FabricRegistry, PoolHealthState,
    PoolSurfaceKind, SurfaceLaneKind, SurfaceLeaseDenied, SurfaceLeaseGuard, SurfaceOutcomeAction,
};
use crate::protocol::acp::{
    extract_acp_result_fallback_text, extract_acp_update_chunk, find_acp_surface,
    is_acp_attempt_reset_notification, scan_installed_acp_agents, AcpAgentDescriptor,
    AcpPermissionPolicy, AcpPromptOutcome, AcpSessionModels, AcpTransport, StdioAcpSession,
    StdioAcpSessionConfig,
};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ACP_BRAIN_PRIORITY_ORDER: &[&str] = &[
    "opencode",
    "antigravity",
    "gemini_cli",
    "claude",
    "codex",
];
const ACP_BRAIN_LARGE_PROMPT_BYTES: u64 = 64_000;
const ACP_BRAIN_OPENCODE_LARGE_PROMPT_BYTES: usize = 120_000;
const ACP_BRAIN_LARGE_PROMPT_STREAK_DEMOTE_BYTES: usize = 100_000;
const ACP_BRAIN_LARGE_PROMPT_PRIORITY_ORDER: &[&str] = &[
    "antigravity",
    "claude",
    "codex",
    "gemini_cli",
    "opencode",
];
const ACP_BRAIN_RELIABILITY_WINDOW_MS: u64 = 30 * 60 * 1000;
const ACP_BRAIN_RELIABILITY_SAMPLE_LIMIT: usize = 32;
const ACP_BRAIN_RELIABILITY_STREAK_DEMOTE: u32 = 2;
const ACP_BRAIN_RELIABILITY_STREAK_SEVERE: u32 = 4;
const ACP_BRAIN_RELIABILITY_RATIO_MIN_SAMPLES: u32 = 3;
const ACP_BRAIN_RELIABILITY_RATIO_DEMOTE: f64 = 0.40;
const ACP_BRAIN_RELIABILITY_RATIO_SEVERE_MIN_SAMPLES: u32 = 4;
const ACP_BRAIN_RELIABILITY_RATIO_SEVERE: f64 = 0.75;

const ACP_BRAIN_PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
const ACP_BRAIN_PROMPT_HARD_CAP: Duration = Duration::from_secs(600);
const ACP_BRAIN_PROMPT_ACTIVE_EXTENSION: Duration = Duration::from_secs(120);
const ACP_BRAIN_OPENCODE_LARGE_PROMPT_TIMEOUT: Duration = Duration::from_secs(150);
const ACP_BRAIN_FIRST_PROGRESS_TIMEOUT: Duration = Duration::from_secs(75);
const ACP_BRAIN_FIRST_PROGRESS_MAX_TIMEOUT: Duration = Duration::from_secs(150);
const ACP_BRAIN_IDLE_STREAM_TIMEOUT: Duration = Duration::from_secs(90);
const ACP_BRAIN_LEASE_TTL_SECS: u64 = 360;
const ACP_BRAIN_LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
const ACP_BRAIN_MAX_SPACING_WAIT_MS: u64 = 5_000;
const MAX_ACP_RETRY_AFTER_SECS: u64 = 365 * 86_400;
const EPOCH_MS_THRESHOLD: u64 = 1_000_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntheticAcp429BackoffDisposition {
    /// Genuine upstream rate limit, cooldown, circuit breaker, quota exhaustion, or non-ACP error.
    NotLocalPacing,
    /// Synthetic 429 caused purely by local ACP concurrency, launch-spacing, or rolling
    /// velocity-cap pacing (plus optional overflow/empty/non-json retries when healthy peers
    /// were momentarily paced). Never triggers quota friction or Studio QUOTA LIMIT banners.
    SuppressFriction,
    /// Synthetic 429 where at least one healthy candidate was locally pacing-busy AND another
    /// candidate hit a non-quota transport/auth failure (`timeout`, `failed`, `unauthenticated`,
    /// `cancelled`). Never triggers quota friction or Studio QUOTA LIMIT banners; callers that
    /// classify homeostasis friction may map `has_transport_failure: true` to `TransportError`.
    NonQuotaBusyFallback { has_transport_failure: bool },
}

fn excluded_entries_indicate_local_pacing(progress: &serde_json::Value) -> bool {
    let Some(excluded) = progress.get("excluded").and_then(Value::as_array) else {
        return false;
    };
    if excluded.is_empty() {
        return false;
    }
    let mut saw_local_pacing = false;
    for entry in excluded {
        if !entry.is_object() {
            return false;
        }
        let reason = entry.get("reason").and_then(Value::as_str).unwrap_or("");
        match reason {
            "velocity_capped"
            | "local_velocity_cap"
            | "velocity_budget_exhausted"
            | "launch_spacing_wait"
            | "concurrency_full" => {
                saw_local_pacing = true;
            }
            "disabled" => {}
            "upstream_exhausted"
            | "upstream_rate_limited"
            | "cooldown"
            | "cooling_or_unroutable"
            | "rate_limited"
            | "circuit_open"
            | "unauthenticated"
            | "disconnected" => {}
            _ => return false,
        }
    }
    saw_local_pacing
}

pub fn classify_local_acp_pacing_backoff(
    http_status: Option<u16>,
    progress: Option<&serde_json::Value>,
) -> SyntheticAcp429BackoffDisposition {
    if http_status != Some(429) {
        return SyntheticAcp429BackoffDisposition::NotLocalPacing;
    }
    let Some(progress) = progress else {
        return SyntheticAcp429BackoffDisposition::NotLocalPacing;
    };
    if progress.get("wire").and_then(Value::as_str) != Some("acp_stdio") {
        return SyntheticAcp429BackoffDisposition::NotLocalPacing;
    }

    let attempts = progress.get("attempts").and_then(Value::as_array);
    let Some(attempts) = attempts.filter(|arr| !arr.is_empty()) else {
        return if excluded_entries_indicate_local_pacing(progress) {
            SyntheticAcp429BackoffDisposition::SuppressFriction
        } else {
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        };
    };

    let mut saw_local_pacing = false;
    let mut saw_non_quota_failure = false;
    let mut saw_transport_failure = false;

    for att in attempts {
        if !att.is_object() {
            return SyntheticAcp429BackoffDisposition::NotLocalPacing;
        }
        if matches!(
            att.get("http_status").and_then(Value::as_u64),
            Some(429 | 402)
        ) {
            return SyntheticAcp429BackoffDisposition::NotLocalPacing;
        }
        let outcome = att
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| att.get("outcome").and_then(Value::as_str))
            .unwrap_or("");
        let detail_lower = att
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();

        match outcome {
            "concurrency_full"
            | "launch_spacing_wait"
            | "velocity_budget_exhausted"
            | "local_velocity_cap"
            | "velocity_capped" => {
                saw_local_pacing = true;
            }
            "lease_denied" => {
                if detail_lower.contains("in cooldown")
                    || detail_lower.contains("cooldown")
                    || detail_lower.contains("circuit breaker")
                    || detail_lower.contains("disabled")
                    || detail_lower.contains("quota")
                {
                    return SyntheticAcp429BackoffDisposition::NotLocalPacing;
                } else if detail_lower.contains("concurrency full")
                    || detail_lower.contains("launch spacing")
                    || detail_lower.contains("spacing")
                    || detail_lower.contains("velocity budget")
                {
                    saw_local_pacing = true;
                } else {
                    return SyntheticAcp429BackoffDisposition::NotLocalPacing;
                }
            }
            "skipped_degraded_overflow"
            | "skipped_large_prompt_overflow"
            | "disabled"
            | "lease_registry_unavailable"
            | "non_json_output"
            | "malformed_decision_json"
            | "empty_final_text"
            | "oversized_output" => {}
            "timeout" | "failed" => {
                saw_non_quota_failure = true;
                saw_transport_failure = true;
            }
            "unauthenticated" | "cancelled" => {
                saw_non_quota_failure = true;
            }
            _ => return SyntheticAcp429BackoffDisposition::NotLocalPacing,
        }
    }

    if !saw_local_pacing && excluded_entries_indicate_local_pacing(progress) {
        saw_local_pacing = true;
    }

    if !saw_local_pacing {
        SyntheticAcp429BackoffDisposition::NotLocalPacing
    } else if saw_non_quota_failure {
        SyntheticAcp429BackoffDisposition::NonQuotaBusyFallback {
            has_transport_failure: saw_transport_failure,
        }
    } else {
        SyntheticAcp429BackoffDisposition::SuppressFriction
    }
}

pub fn is_local_acp_concurrency_pacing_backoff(
    http_status: Option<u16>,
    progress: Option<&serde_json::Value>,
) -> bool {
    !matches!(
        classify_local_acp_pacing_backoff(http_status, progress),
        SyntheticAcp429BackoffDisposition::NotLocalPacing
    )
}

fn acp_now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn is_acp_quota_or_rate_limit_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("free-limit")
        || low.contains("free usage limit")
        || low.contains("usage limit")
        || low.contains("usage_limit")
        || low.contains("rate limit")
        || low.contains("rate_limit")
        || low.contains("quota")
        || low.contains("insufficient_quota")
        || low.contains("resource_exhausted")
        || low.contains("exhausted")
        || low.contains("\"status\":429")
        || low.contains("\"status\": 429")
        || low.contains("\"code\":429")
        || low.contains("\"code\": 429")
        || low.contains("http 429")
        || low.contains("too many requests")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AcpErrorMetadata {
    http_status: Option<u16>,
    retry_after_secs: Option<u64>,
    is_abuse: bool,
    is_quota_or_rate_limit: bool,
    outcome_tag: &'static str,
}

fn for_each_key_value_token<'a>(
    text: &'a str,
    keys: &[&str],
    mut visit: impl FnMut(&'a str) -> bool,
) {
    let lower = text.to_ascii_lowercase();
    for key in keys {
        let key_low = key.to_ascii_lowercase();
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(&key_low) {
            let start = from + rel;
            let end = start + key_low.len();
            let prev_ok = start == 0
                || (!text.as_bytes()[start - 1].is_ascii_alphanumeric()
                    && text.as_bytes()[start - 1] != b'_');
            if !prev_ok {
                from = end;
                continue;
            }
            let mut rest = &text[end..];
            if let Some(after_q) = rest.strip_prefix('"') {
                rest = after_q;
            }
            rest = rest.trim_start();
            let sep = rest.as_bytes().first().copied();
            if !matches!(sep, Some(b':' | b'=')) {
                from = end;
                continue;
            }
            rest = rest[1..].trim_start();
            if let Some(after_open_q) = rest.strip_prefix('"') {
                if let Some(close_q) = after_open_q.find('"') {
                    let val = after_open_q[..close_q].trim();
                    if !val.is_empty() && visit(val) {
                        return;
                    }
                }
            } else {
                let tok_end = rest
                    .find(|c: char| {
                        c.is_whitespace() || matches!(c, ',' | '}' | ']' | ')' | ';' | '"')
                    })
                    .unwrap_or(rest.len());
                let val = rest[..tok_end].trim().trim_end_matches('.');
                if !val.is_empty() && visit(val) {
                    return;
                }
            }
            from = end;
        }
    }
}

fn find_key_value_token<'a>(text: &'a str, keys: &[&str]) -> Option<&'a str> {
    let mut found = None;
    for_each_key_value_token(text, keys, |val| {
        found = Some(val);
        true
    });
    found
}

fn parse_acp_duration_ms(raw: &str, require_entire: bool) -> Option<u64> {
    let trimmed = if require_entire {
        raw.trim()
    } else {
        raw.trim_start()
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
    let max_ms = MAX_ACP_RETRY_AFTER_SECS.saturating_mul(1000);
    (rounded_ms <= max_ms).then_some(rounded_ms)
}

fn parse_acp_duration_secs(raw: &str, default_unit_is_ms: bool) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        let secs = if default_unit_is_ms {
            if n == 0 {
                0
            } else {
                n.saturating_add(999) / 1000
            }
        } else {
            n
        };
        return (secs <= MAX_ACP_RETRY_AFTER_SECS).then_some(secs);
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        if f.is_finite() && f >= 0.0 {
            let secs_f = if default_unit_is_ms { f / 1000.0 } else { f };
            let secs = secs_f.ceil().min(u64::MAX as f64) as u64;
            return (secs <= MAX_ACP_RETRY_AFTER_SECS).then_some(secs);
        }
    }
    let ms = parse_acp_duration_ms(trimmed, true)?;
    let secs = if ms == 0 {
        0
    } else {
        ms.saturating_add(999) / 1000
    };
    (secs <= MAX_ACP_RETRY_AFTER_SECS).then_some(secs)
}

fn extract_acp_http_status(err: &str) -> Option<u16> {
    let mut numeric_status: Option<u16> = None;
    for_each_key_value_token(
        err,
        &["http_status", "statusCode", "status_code", "status", "code"],
        |raw| {
            if let Ok(code) = raw.parse::<u16>() {
                if (400..=599).contains(&code) {
                    numeric_status = Some(code);
                    return true;
                }
            }
            false
        },
    );
    if numeric_status.is_some() {
        return numeric_status;
    }

    let low = err.to_ascii_lowercase();
    for (status, patterns) in [
        (429u16, &["http 429", "status 429", "429 too many requests"][..]),
        (403u16, &["http 403", "status 403", "403 forbidden"][..]),
        (401u16, &["http 401", "status 401", "401 unauthorized"][..]),
        (402u16, &["http 402", "status 402", "402 payment"][..]),
        (503u16, &["http 503", "status 503", "503 service unavailable"][..]),
        (502u16, &["http 502", "status 502", "502 bad gateway"][..]),
        (504u16, &["http 504", "status 504", "504 gateway timeout"][..]),
        (529u16, &["http 529", "status 529"][..]),
        (500u16, &["http 500", "status 500", "500 internal server error"][..]),
    ] {
        if patterns.iter().any(|p| low.contains(p)) {
            return Some(status);
        }
    }

    // Map Gemini / Google gRPC canonical `"status"` strings when no numeric HTTP code was present.
    let mut grpc_status: Option<u16> = None;
    for_each_key_value_token(err, &["status"], |raw| {
        let mapped = match raw.to_ascii_uppercase().as_str() {
            "UNAVAILABLE" => Some(503),
            "RESOURCE_EXHAUSTED" => Some(429),
            "UNAUTHENTICATED" => Some(401),
            "PERMISSION_DENIED" => Some(403),
            "DEADLINE_EXCEEDED" => Some(504),
            "INTERNAL" => Some(500),
            _ => None,
        };
        if let Some(code) = mapped {
            grpc_status = Some(code);
            return true;
        }
        false
    });
    grpc_status
}

fn extract_acp_retry_after_secs(err: &str, now_unix: u64) -> Option<u64> {
    if let Some(raw) = find_key_value_token(err, &["retryAfterMs", "retry_after_ms"]) {
        if let Some(secs) = parse_acp_duration_secs(raw, true) {
            return Some(secs);
        }
    }
    if let Some(raw) = find_key_value_token(err, &["retryDelay", "retry_delay"]) {
        if let Some(secs) = parse_acp_duration_secs(raw, false) {
            return Some(secs);
        }
    }
    if let Some(raw) = find_key_value_token(err, &["retry_after", "retryAfter"]) {
        if let Some(secs) = parse_acp_duration_secs(raw, false) {
            return Some(secs);
        }
    }
    if let Some(raw) = find_key_value_token(err, &["resets_in_seconds", "resetsInSeconds"]) {
        if let Some(secs) = parse_acp_duration_secs(raw, false) {
            return Some(secs);
        }
    }
    if let Some(raw) = find_key_value_token(err, &["resets_at", "reset_at", "resetsAt", "resetAt"]) {
        if let Ok(mut ts) = raw.parse::<u64>() {
            if ts > EPOCH_MS_THRESHOLD {
                ts /= 1000;
            }
            if ts > now_unix {
                let delta = ts - now_unix;
                if delta <= MAX_ACP_RETRY_AFTER_SECS {
                    return Some(delta);
                }
            }
        }
    }
    // Bounded natural-language fallback ("retry in 38.4s", "try again in 5s").
    let low = err.to_ascii_lowercase();
    for phrase in [
        "retry in ",
        "retry after ",
        "try again in ",
        "try again after ",
    ] {
        let mut from = 0usize;
        while let Some(rel) = low[from..].find(phrase) {
            let after = from + rel + phrase.len();
            if let Some(ms) = parse_acp_duration_ms(&low[after..], false) {
                let secs = if ms == 0 {
                    0
                } else {
                    ms.saturating_add(999) / 1000
                };
                if secs <= MAX_ACP_RETRY_AFTER_SECS {
                    return Some(secs);
                }
            }
            from = after;
        }
    }
    None
}

fn parse_acp_error_metadata(err: &str, now_unix: u64) -> AcpErrorMetadata {
    let explicit_status = extract_acp_http_status(err);
    let is_quota_or_rl = is_acp_quota_or_rate_limit_error(err)
        || matches!(explicit_status, Some(429 | 402));
    let http_status = explicit_status.or_else(|| is_quota_or_rl.then_some(429));
    let is_abuse = detect_abuse_or_tos_signal(http_status, err).is_some();
    let retry_after_secs = extract_acp_retry_after_secs(err, now_unix);
    let low = err.to_ascii_lowercase();
    let outcome_tag = if is_abuse {
        "abuse_breaker"
    } else if low.contains("cancelled") {
        "cancelled"
    } else if low.contains("timed out") || low.contains("stalled") {
        "timeout"
    } else if is_quota_or_rl {
        "rate_limited"
    } else if matches!(http_status, Some(401 | 403)) {
        "unauthenticated"
    } else {
        "failed"
    };
    AcpErrorMetadata {
        http_status,
        retry_after_secs,
        is_abuse,
        is_quota_or_rate_limit: is_quota_or_rl,
        outcome_tag,
    }
}

fn scaled_first_progress_timeout(prompt_bytes: u64) -> Duration {
    let extra_secs = prompt_bytes.saturating_sub(65_536) / 4_096;
    let total_secs = ACP_BRAIN_FIRST_PROGRESS_TIMEOUT
        .as_secs()
        .saturating_add(extra_secs)
        .min(ACP_BRAIN_FIRST_PROGRESS_MAX_TIMEOUT.as_secs());
    Duration::from_secs(total_secs)
}

fn is_opencode_agent(agent_id: &str) -> bool {
    agent_id.trim().eq_ignore_ascii_case("opencode")
}

fn is_large_acp_prompt(prompt_bytes: u64) -> bool {
    prompt_bytes >= ACP_BRAIN_LARGE_PROMPT_BYTES
}

fn acp_brain_prompt_timeout_for_attempt(
    agent_id: &str,
    prompt_bytes: u64,
    has_fallback_candidate: bool,
) -> Duration {
    if has_fallback_candidate
        && is_opencode_agent(agent_id)
        && is_large_acp_prompt(prompt_bytes)
    {
        ACP_BRAIN_PROMPT_TIMEOUT.min(ACP_BRAIN_OPENCODE_LARGE_PROMPT_TIMEOUT)
    } else {
        ACP_BRAIN_PROMPT_TIMEOUT
    }
}

#[cfg(test)]
fn acp_brain_prompt_timeout(agent_id: &str, prompt_bytes: u64) -> Duration {
    acp_brain_prompt_timeout_for_attempt(agent_id, prompt_bytes, true)
}

fn acp_prompt_size_tier(agent_id: &str, prompt_bytes: u64) -> u8 {
    if is_large_acp_prompt(prompt_bytes) && is_opencode_agent(agent_id) {
        1
    } else {
        0
    }
}

fn acp_brain_priority_rank_for_prompt(id: &str, prompt_bytes: u64) -> (usize, String) {
    let order = if is_large_acp_prompt(prompt_bytes) {
        ACP_BRAIN_LARGE_PROMPT_PRIORITY_ORDER
    } else {
        ACP_BRAIN_PRIORITY_ORDER
    };
    let norm = id.trim().to_ascii_lowercase();
    let idx = order
        .iter()
        .position(|&wanted| wanted == norm)
        .unwrap_or(order.len());
    (idx, norm)
}

fn acp_brain_priority_rank(id: &str) -> (usize, String) {
    acp_brain_priority_rank_for_prompt(id, 0)
}

fn order_installed_acp_brain_agents(agents: Vec<AcpAgentDescriptor>) -> Vec<AcpAgentDescriptor> {
    let mut installed: Vec<AcpAgentDescriptor> = agents
        .into_iter()
        .filter(|a| a.installed && a.transport == AcpTransport::StdioAcp)
        .collect();
    installed.sort_by_key(|a| acp_brain_priority_rank(&a.id));
    installed
}

/// Return all currently installed `StdioAcp` agents ordered deterministically
/// for reliable pure-JSON persona inference (`opencode`, `antigravity`,
/// `gemini_cli`, `claude`, `codex`, then any custom installed `StdioAcp` agents).
pub fn list_installed_acp_brain_agents() -> Vec<AcpAgentDescriptor> {
    order_installed_acp_brain_agents(scan_installed_acp_agents())
}

fn is_auto_agent_selector(preferred: Option<&str>) -> bool {
    match preferred.map(str::trim) {
        None | Some("") => true,
        Some(raw) => raw.eq_ignore_ascii_case("auto"),
    }
}

pub(crate) fn resolve_acp_brain_agent_from(
    agents: &[AcpAgentDescriptor],
    preferred: Option<&str>,
) -> Option<AcpAgentDescriptor> {
    let ordered = order_installed_acp_brain_agents(agents.to_vec());
    if is_auto_agent_selector(preferred) {
        return ordered.into_iter().next();
    }
    let raw = preferred?.trim();
    let canonical = find_acp_surface(raw).map(|spec| spec.id).unwrap_or(raw);
    ordered
        .into_iter()
        .find(|a| a.id.eq_ignore_ascii_case(canonical) || a.id.eq_ignore_ascii_case(raw))
}

/// Resolve the default or preferred installed `StdioAcp` brain agent.
///
/// - When `preferred` is `None`, `Some("")`, or `Some("auto")`, selects the highest-priority
///   installed `StdioAcp` agent in deterministic order:
///   `["opencode", "antigravity", "gemini_cli", "claude", "codex"]` + custom installed agents.
/// - When `preferred` names a specific agent id or alias, matches that agent strictly among
///   installed `StdioAcp` agents and returns `None` if unavailable.
pub fn resolve_default_acp_brain_agent(preferred: Option<&str>) -> Option<AcpAgentDescriptor> {
    let installed = list_installed_acp_brain_agents();
    resolve_acp_brain_agent_from(&installed, preferred)
}

fn acp_brain_streak_demote_threshold(prompt_bytes: u64) -> u32 {
    if prompt_bytes >= ACP_BRAIN_LARGE_PROMPT_STREAK_DEMOTE_BYTES as u64 {
        1
    } else {
        ACP_BRAIN_RELIABILITY_STREAK_DEMOTE
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AcpOutputReliability {
    recent_samples: u32,
    recent_output_failures: u32,
    consecutive_output_failures: u32,
}

impl AcpOutputReliability {
    fn output_failure_rate(self) -> f64 {
        if self.recent_samples == 0 {
            0.0
        } else {
            f64::from(self.recent_output_failures) / f64::from(self.recent_samples)
        }
    }

    fn penalty_tier_for_prompt(self, prompt_bytes: u64) -> u8 {
        let rate = self.output_failure_rate();
        let streak_demote = acp_brain_streak_demote_threshold(prompt_bytes);
        if self.consecutive_output_failures >= ACP_BRAIN_RELIABILITY_STREAK_SEVERE
            || (self.recent_samples >= ACP_BRAIN_RELIABILITY_RATIO_SEVERE_MIN_SAMPLES
                && rate >= ACP_BRAIN_RELIABILITY_RATIO_SEVERE)
        {
            2
        } else if self.consecutive_output_failures >= streak_demote
            || (self.recent_samples >= ACP_BRAIN_RELIABILITY_RATIO_MIN_SAMPLES
                && rate >= ACP_BRAIN_RELIABILITY_RATIO_DEMOTE)
        {
            1
        } else {
            0
        }
    }

    #[cfg(test)]
    fn penalty_tier(self) -> u8 {
        self.penalty_tier_for_prompt(0)
    }

    fn is_degraded_for_prompt(self, prompt_bytes: u64) -> bool {
        self.penalty_tier_for_prompt(prompt_bytes) > 0
    }

    #[cfg(test)]
    fn is_degraded(self) -> bool {
        self.is_degraded_for_prompt(0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AcpCandidateRoutingTier {
    reliability_tier: u8,
    prompt_size_tier: u8,
    output_reliability: AcpOutputReliability,
}

impl AcpCandidateRoutingTier {
    fn for_candidate(
        agent_id: &str,
        prompt_bytes: u64,
        output_reliability: AcpOutputReliability,
    ) -> Self {
        Self {
            reliability_tier: output_reliability.penalty_tier_for_prompt(prompt_bytes),
            prompt_size_tier: acp_prompt_size_tier(agent_id, prompt_bytes),
            output_reliability,
        }
    }

    fn sort_tuple(self) -> (u8, u8) {
        (self.reliability_tier, self.prompt_size_tier)
    }
}

fn extract_prompt_bytes_from_event_detail(detail: &str) -> Option<u64> {
    let lower = detail.to_ascii_lowercase();
    let needle = "prompt_bytes=";
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(needle) {
        let start = from + rel;
        let prev_ok = start == 0
            || (!detail.as_bytes()[start - 1].is_ascii_alphanumeric()
                && detail.as_bytes()[start - 1] != b'_');
        let val_start = start + needle.len();
        if prev_ok {
            let rest = &detail[val_start..];
            let digits_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits_end > 0 {
                if let Ok(parsed) = rest[..digits_end].parse::<u64>() {
                    return Some(parsed);
                }
            }
        }
        from = val_start;
    }
    None
}

fn summarize_acp_output_reliability<'a, I>(
    recent_events_newest_first: I,
    target_prompt_bytes: u64,
) -> AcpOutputReliability
where
    I: IntoIterator<Item = (&'a str, Option<&'a str>)>,
{
    let target_large = is_large_acp_prompt(target_prompt_bytes);
    let mut recent_samples: u32 = 0;
    let mut recent_output_failures: u32 = 0;
    let mut consecutive_output_failures: u32 = 0;
    let mut streak_broken = false;

    for (outcome, detail) in recent_events_newest_first {
        if recent_samples as usize >= ACP_BRAIN_RELIABILITY_SAMPLE_LIMIT {
            break;
        }
        let is_output_failure = match outcome {
            "non_json_output" | "empty_final_text" | "timeout" => true,
            "succeeded" => false,
            _ => continue,
        };
        if let Some(event_bytes) = detail.and_then(extract_prompt_bytes_from_event_detail) {
            if is_large_acp_prompt(event_bytes) != target_large {
                continue;
            }
        }
        recent_samples = recent_samples.saturating_add(1);
        if is_output_failure {
            recent_output_failures = recent_output_failures.saturating_add(1);
            if !streak_broken {
                consecutive_output_failures = consecutive_output_failures.saturating_add(1);
            }
        } else {
            streak_broken = true;
        }
    }

    AcpOutputReliability {
        recent_samples,
        recent_output_failures,
        consecutive_output_failures,
    }
}

fn recent_acp_output_reliability(
    fabric: &FabricRegistry,
    surface_slug: &str,
    now_unix_ms: u64,
    prompt_bytes: u64,
) -> AcpOutputReliability {
    let cutoff_ms = now_unix_ms.saturating_sub(ACP_BRAIN_RELIABILITY_WINDOW_MS);
    let cutoff_sql = i64::try_from(cutoff_ms).unwrap_or(i64::MAX);
    let limit_sql = i64::try_from(ACP_BRAIN_RELIABILITY_SAMPLE_LIMIT).unwrap_or(32);

    let Ok(mut stmt) = fabric.db.prepare(
        "SELECT outcome, detail
         FROM surface_usage_events
         WHERE surface=?1
           AND lane_kind=?2
           AND launched_unix_ms>=?3
           AND outcome IN ('succeeded','non_json_output','empty_final_text','timeout')
         ORDER BY launched_unix_ms DESC, event_id DESC
         LIMIT ?4",
    ) else {
        return AcpOutputReliability::default();
    };

    let Ok(rows) = stmt.query_map(
        rusqlite::params![
            surface_slug,
            SurfaceLaneKind::BrainAcp.as_str(),
            cutoff_sql,
            limit_sql,
        ],
        |row| {
            let outcome: String = row.get(0)?;
            let detail: Option<String> = row.get(1)?;
            Ok((outcome, detail))
        },
    ) else {
        return AcpOutputReliability::default();
    };

    let events: Vec<(String, Option<String>)> = rows.filter_map(Result::ok).collect();
    summarize_acp_output_reliability(
        events.iter().map(|(o, d)| (o.as_str(), d.as_deref())),
        prompt_bytes,
    )
}

#[derive(Clone, Debug)]
struct AcpCandidateState {
    disabled: bool,
    circuit_open: bool,
    circuit_requires_manual_reset: bool,
    circuit_reason: Option<String>,
    routable: bool,
    unroutable_reason: Option<&'static str>,
    velocity_capped: bool,
    velocity_capped_window: Option<String>,
    velocity_used: Option<u32>,
    velocity_limit: Option<u32>,
    earliest_retry_unix: Option<u64>,
    active_inflight: u32,
    max_concurrent_inflight: u32,
    headroom: f64,
    last_launch_unix_ms: u64,
    output_reliability: AcpOutputReliability,
}

impl Default for AcpCandidateState {
    fn default() -> Self {
        Self {
            disabled: false,
            circuit_open: false,
            circuit_requires_manual_reset: false,
            circuit_reason: None,
            routable: true,
            unroutable_reason: None,
            velocity_capped: false,
            velocity_capped_window: None,
            velocity_used: None,
            velocity_limit: None,
            earliest_retry_unix: None,
            active_inflight: 0,
            max_concurrent_inflight: 2,
            headroom: 1.0,
            last_launch_unix_ms: 0,
            output_reliability: AcpOutputReliability::default(),
        }
    }
}

#[derive(Clone, Debug)]
struct AcpBrainCandidatePlan {
    matched_installed_count: usize,
    eligible: Vec<AcpAgentDescriptor>,
    candidate_tiers: HashMap<String, AcpCandidateRoutingTier>,
    all_require_manual_reset: bool,
    all_disabled: bool,
    earliest_retry_unix: Option<u64>,
    exclusion_reasons: Vec<Value>,
}

fn update_earliest_unix(slot: &mut Option<u64>, candidate: Option<u64>) {
    if let Some(ts) = candidate {
        *slot = Some(slot.map_or(ts, |prev| prev.min(ts)));
    }
}

fn update_latest_unix(slot: &mut Option<u64>, candidate: Option<u64>) {
    if let Some(ts) = candidate {
        *slot = Some(slot.map_or(ts, |prev| prev.max(ts)));
    }
}

fn apply_safety_snapshot_to_candidate_state(
    state: &mut AcpCandidateState,
    snap: &crate::fabric::SurfaceSafetySnapshot,
    now_unix_ms: u64,
) {
    let now_unix = now_unix_ms / 1000;
    state.disabled = state.disabled || snap.explicitly_disabled;
    state.active_inflight = snap.active_inflight;
    state.max_concurrent_inflight = snap.envelope.max_concurrent_inflight.max(1);
    state.headroom = snap.headroom.unwrap_or(1.0).clamp(0.0, 1.0);
    state.last_launch_unix_ms = snap.last_launch_unix_ms.unwrap_or(0);

    if let Some(cb) = snap.circuit_breaker.as_ref() {
        state.circuit_open = true;
        state.circuit_requires_manual_reset =
            state.circuit_requires_manual_reset || cb.requires_manual_reset;
        state.circuit_reason = Some(cb.reason.clone());
        state.routable = false;
        if !cb.requires_manual_reset && cb.reset_at_unix > now_unix {
            update_latest_unix(&mut state.earliest_retry_unix, Some(cb.reset_at_unix));
        }
    }

    match &snap.health {
        PoolHealthState::CircuitOpen {
            reset_at_unix,
            requires_manual_reset,
            reason,
            ..
        } if *requires_manual_reset || now_unix < *reset_at_unix => {
            state.circuit_open = true;
            state.circuit_requires_manual_reset =
                state.circuit_requires_manual_reset || *requires_manual_reset;
            if state.circuit_reason.is_none() {
                state.circuit_reason = Some(reason.clone());
            }
            state.routable = false;
            if !*requires_manual_reset && *reset_at_unix > now_unix {
                update_latest_unix(&mut state.earliest_retry_unix, Some(*reset_at_unix));
            }
        }
        other => {
            if !other.is_routable_at(now_unix) {
                state.routable = false;
                let (reason, health_retry) = match other {
                    PoolHealthState::Exhausted { reset_at_unix } => (
                        "upstream_exhausted",
                        (*reset_at_unix > now_unix).then_some(*reset_at_unix),
                    ),
                    PoolHealthState::RateLimited { retry_after_unix } => (
                        "upstream_rate_limited",
                        (*retry_after_unix > now_unix).then_some(*retry_after_unix),
                    ),
                    PoolHealthState::Cooldown { reset_at_unix, .. } => (
                        "cooldown",
                        (*reset_at_unix > now_unix).then_some(*reset_at_unix),
                    ),
                    PoolHealthState::Unauthenticated => (
                        "unauthenticated",
                        snap.reset_at_unix.filter(|&ts| ts > now_unix),
                    ),
                    PoolHealthState::Disconnected { .. } => (
                        "disconnected",
                        snap.reset_at_unix.filter(|&ts| ts > now_unix),
                    ),
                    _ => (
                        "cooling_or_unroutable",
                        snap.reset_at_unix.filter(|&ts| ts > now_unix),
                    ),
                };
                state.unroutable_reason = Some(reason);
                update_latest_unix(
                    &mut state.earliest_retry_unix,
                    health_retry.or_else(|| snap.reset_at_unix.filter(|&ts| ts > now_unix)),
                );
            }
        }
    }

    let rpm_full = snap
        .envelope
        .max_requests_per_minute
        .is_some_and(|cap| snap.used_last_minute >= cap);
    let rph_full = snap
        .envelope
        .max_requests_per_hour
        .is_some_and(|cap| snap.used_last_hour >= cap);
    let rpd_full = snap
        .envelope
        .max_requests_per_day
        .is_some_and(|cap| snap.used_last_day >= cap);
    if rpm_full || rph_full || rpd_full {
        state.velocity_capped = true;
        let capped_window = snap.velocity_capped_window.clone().unwrap_or_else(|| {
            if rpd_full {
                "day".to_owned()
            } else if rph_full {
                "hour".to_owned()
            } else {
                "minute".to_owned()
            }
        });
        let (used, limit) = match capped_window.as_str() {
            "day" => (Some(snap.used_last_day), snap.envelope.max_requests_per_day),
            "hour" => (Some(snap.used_last_hour), snap.envelope.max_requests_per_hour),
            "minute" => (
                Some(snap.used_last_minute),
                snap.envelope.max_requests_per_minute,
            ),
            _ => {
                if rpd_full {
                    (Some(snap.used_last_day), snap.envelope.max_requests_per_day)
                } else if rph_full {
                    (Some(snap.used_last_hour), snap.envelope.max_requests_per_hour)
                } else {
                    (
                        Some(snap.used_last_minute),
                        snap.envelope.max_requests_per_minute,
                    )
                }
            }
        };
        state.velocity_capped_window = Some(capped_window);
        state.velocity_used = used;
        state.velocity_limit = limit;
        let velocity_retry_unix = snap
            .next_velocity_slot_unix_ms
            .map(|ms| ms.div_ceil(1000))
            .unwrap_or_else(|| {
                let cap_wait_secs = if rpd_full {
                    3_600
                } else if rph_full {
                    300
                } else {
                    60
                };
                now_unix.saturating_add(cap_wait_secs)
            });
        update_latest_unix(&mut state.earliest_retry_unix, Some(velocity_retry_unix));
    }

    if state.circuit_requires_manual_reset {
        state.earliest_retry_unix = None;
    }
}

fn candidate_state_from_fabric(
    fabric: &FabricRegistry,
    agent: &AcpAgentDescriptor,
    now_unix_ms: u64,
    prompt_bytes: u64,
) -> AcpCandidateState {
    let now_unix = now_unix_ms / 1000;
    let mut state = AcpCandidateState {
        disabled: fabric.is_surface_explicitly_disabled(&agent.id),
        ..Default::default()
    };

    if let Ok(Some(cb)) = fabric.active_surface_circuit_breaker(&agent.id, now_unix) {
        state.circuit_open = true;
        state.circuit_requires_manual_reset = cb.requires_manual_reset;
        state.circuit_reason = Some(cb.reason);
        state.routable = false;
        if !cb.requires_manual_reset && cb.reset_at_unix > now_unix {
            update_latest_unix(&mut state.earliest_retry_unix, Some(cb.reset_at_unix));
        }
    }

    let Some(surface_kind) = parse_surface_kind(&agent.id) else {
        if state.circuit_requires_manual_reset {
            state.earliest_retry_unix = None;
        }
        return state;
    };
    state.output_reliability = recent_acp_output_reliability(
        fabric,
        surface_kind.surface_slug(),
        now_unix_ms,
        prompt_bytes,
    );
    let Ok(snap) = fabric.surface_safety_snapshot(surface_kind, None, now_unix_ms) else {
        if state.circuit_requires_manual_reset {
            state.earliest_retry_unix = None;
        }
        return state;
    };

    apply_safety_snapshot_to_candidate_state(&mut state, &snap, now_unix_ms);
    state
}

fn plan_acp_brain_candidates_from(
    agents: &[AcpAgentDescriptor],
    preferred: Option<&str>,
    no_fallback: bool,
    prompt_bytes: u64,
    states: &HashMap<String, AcpCandidateState>,
) -> AcpBrainCandidatePlan {
    let ordered = order_installed_acp_brain_agents(agents.to_vec());
    let (pool, pinned_primary_id): (Vec<AcpAgentDescriptor>, Option<String>) =
        if is_auto_agent_selector(preferred) {
            (ordered, None)
        } else if let Some(primary) = resolve_acp_brain_agent_from(&ordered, preferred) {
            if no_fallback {
                (vec![primary], None)
            } else {
                let pid = primary.id.clone();
                (ordered, Some(pid))
            }
        } else {
            (Vec::new(), None)
        };

    let matched_installed_count = pool.len();
    let mut eligible_with_state: Vec<(AcpAgentDescriptor, AcpCandidateState)> = Vec::new();
    let mut earliest_retry_unix: Option<u64> = None;
    let mut exclusion_reasons: Vec<Value> = Vec::new();
    let mut non_disabled_count: usize = 0;
    let mut manual_reset_breaker_count: usize = 0;

    for agent in pool {
        let key = agent.id.trim().to_ascii_lowercase();
        let state = states.get(&key).cloned().unwrap_or_default();

        if state.disabled {
            exclusion_reasons.push(json!({
                "agent": agent.id,
                "reason": "disabled",
            }));
            continue;
        }
        non_disabled_count += 1;

        if state.circuit_open {
            if state.circuit_requires_manual_reset {
                manual_reset_breaker_count += 1;
            } else {
                update_earliest_unix(&mut earliest_retry_unix, state.earliest_retry_unix);
            }
            exclusion_reasons.push(json!({
                "agent": agent.id,
                "reason": "circuit_open",
                "requires_manual_reset": state.circuit_requires_manual_reset,
                "detail": state.circuit_reason,
                "retry_after_unix": state.earliest_retry_unix,
            }));
            continue;
        }

        if !state.routable {
            update_earliest_unix(&mut earliest_retry_unix, state.earliest_retry_unix);
            exclusion_reasons.push(json!({
                "agent": agent.id,
                "reason": state.unroutable_reason.unwrap_or("cooling_or_unroutable"),
                "retry_after_unix": state.earliest_retry_unix,
            }));
            continue;
        }

        if state.velocity_capped {
            update_earliest_unix(&mut earliest_retry_unix, state.earliest_retry_unix);
            exclusion_reasons.push(json!({
                "agent": agent.id,
                "reason": "local_velocity_cap",
                "window": state.velocity_capped_window,
                "used": state.velocity_used,
                "limit": state.velocity_limit,
                "retry_after_unix": state.earliest_retry_unix,
            }));
            continue;
        }

        eligible_with_state.push((agent, state));
    }

    // Reliability-, capacity-, prompt-size-, and utilization-aware spread sorting:
    // 1. Output reliability penalty tier ASC (0 reliable < 1 degraded < 2 severely degraded)
    // 2. Has free concurrency slot DESC (lets reliable overflow run when paid harnesses are full)
    // 3. Prompt-size tier ASC (keeps strong harnesses ahead of opencode on >= 64 KB prompts)
    // 4. Lowest utilization ratio (active_inflight / max_concurrent_inflight) ASC
    // 5. Highest headroom DESC
    // 6. Least recently launched (last_launch_unix_ms) ASC
    // 7. Deterministic prompt-size-aware ACP priority tie-break ASC
    eligible_with_state.sort_by(|(a, sa), (b, sb)| {
        let a_tier =
            AcpCandidateRoutingTier::for_candidate(&a.id, prompt_bytes, sa.output_reliability);
        let b_tier =
            AcpCandidateRoutingTier::for_candidate(&b.id, prompt_bytes, sb.output_reliability);
        let a_max = sa.max_concurrent_inflight.max(1);
        let b_max = sb.max_concurrent_inflight.max(1);
        let a_has_free = sa.active_inflight < a_max;
        let b_has_free = sb.active_inflight < b_max;
        let a_util = f64::from(sa.active_inflight) / f64::from(a_max);
        let b_util = f64::from(sb.active_inflight) / f64::from(b_max);
        let a_hr = if sa.headroom.is_finite() {
            sa.headroom.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let b_hr = if sb.headroom.is_finite() {
            sb.headroom.clamp(0.0, 1.0)
        } else {
            0.0
        };
        a_tier
            .reliability_tier
            .cmp(&b_tier.reliability_tier)
            .then_with(|| b_has_free.cmp(&a_has_free))
            .then_with(|| a_tier.prompt_size_tier.cmp(&b_tier.prompt_size_tier))
            .then_with(|| a_util.total_cmp(&b_util))
            .then_with(|| b_hr.total_cmp(&a_hr))
            .then_with(|| sa.last_launch_unix_ms.cmp(&sb.last_launch_unix_ms))
            .then_with(|| {
                acp_brain_priority_rank_for_prompt(&a.id, prompt_bytes)
                    .cmp(&acp_brain_priority_rank_for_prompt(&b.id, prompt_bytes))
            })
    });

    // When `preferred` pins a specific harness (and fallback is allowed), place it first
    // ONLY if it is healthy, within its concurrency cap, AND not output-reliability degraded;
    // remaining healthy harnesses follow in load-balanced spread order.
    if let Some(primary_id) = pinned_primary_id {
        if let Some(pos) = eligible_with_state.iter().position(|(a, s)| {
            a.id.eq_ignore_ascii_case(&primary_id)
                && s.active_inflight < s.max_concurrent_inflight.max(1)
                && !s.output_reliability.is_degraded_for_prompt(prompt_bytes)
        }) {
            if pos > 0 {
                let item = eligible_with_state.remove(pos);
                eligible_with_state.insert(0, item);
            }
        }
    }

    let mut candidate_tiers: HashMap<String, AcpCandidateRoutingTier> =
        HashMap::with_capacity(eligible_with_state.len());
    for (agent, state) in &eligible_with_state {
        let key = agent.id.trim().to_ascii_lowercase();
        candidate_tiers.insert(
            key,
            AcpCandidateRoutingTier::for_candidate(
                &agent.id,
                prompt_bytes,
                state.output_reliability,
            ),
        );
    }

    let eligible: Vec<AcpAgentDescriptor> =
        eligible_with_state.into_iter().map(|(a, _)| a).collect();
    let all_disabled =
        eligible.is_empty() && matched_installed_count > 0 && non_disabled_count == 0;
    let all_require_manual_reset = eligible.is_empty()
        && non_disabled_count > 0
        && manual_reset_breaker_count == non_disabled_count;

    AcpBrainCandidatePlan {
        matched_installed_count,
        eligible,
        candidate_tiers,
        all_require_manual_reset,
        all_disabled,
        earliest_retry_unix,
        exclusion_reasons,
    }
}

#[cfg(test)]
fn resolve_acp_brain_candidates_from(
    agents: &[AcpAgentDescriptor],
    preferred: Option<&str>,
    cooling_ids: &std::collections::HashSet<String>,
    disabled_ids: &std::collections::HashSet<String>,
    inflight: &HashMap<String, (u32, u32)>,
) -> Vec<AcpAgentDescriptor> {
    let mut states: HashMap<String, AcpCandidateState> = HashMap::new();
    for agent in agents {
        let key = agent.id.trim().to_ascii_lowercase();
        let mut st = AcpCandidateState::default();
        if disabled_ids.contains(&key) {
            st.disabled = true;
        }
        if cooling_ids.contains(&key) {
            st.routable = false;
        }
        if let Some(&(active, max)) = inflight.get(&key) {
            st.active_inflight = active;
            st.max_concurrent_inflight = max.max(1);
        }
        states.insert(key, st);
    }
    plan_acp_brain_candidates_from(agents, preferred, false, 0, &states).eligible
}

fn plan_acp_brain_candidates(preferred: Option<&str>, prompt_bytes: u64) -> AcpBrainCandidatePlan {
    let installed = list_installed_acp_brain_agents();
    let no_fallback = std::env::var("AI_PERSONAS_ACP_NO_FALLBACK")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    let now_unix_ms = acp_now_unix_ms();
    let mut states: HashMap<String, AcpCandidateState> = HashMap::new();
    if let Ok(fabric) = FabricRegistry::open_default() {
        for agent in &installed {
            let key = agent.id.trim().to_ascii_lowercase();
            states.insert(
                key,
                candidate_state_from_fabric(&fabric, agent, now_unix_ms, prompt_bytes),
            );
        }
    }
    plan_acp_brain_candidates_from(&installed, preferred, no_fallback, prompt_bytes, &states)
}

fn resolve_acp_candidate_model(
    requested_model: &str,
    agent_id: &str,
    attempt_idx: usize,
    fabric_preferred_model: Option<&str>,
) -> Option<String> {
    let clean_pref = fabric_preferred_model
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("auto")
                && !s.eq_ignore_ascii_case("default")
        })
        .map(str::to_owned);

    if attempt_idx > 0 {
        return clean_pref;
    }

    let trimmed = requested_model.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("auto")
        || trimmed.eq_ignore_ascii_case("default")
    {
        return clean_pref;
    }

    let prefix = format!("acp/{agent_id}:");
    if trimmed
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
    {
        let rest = trimmed[prefix.len()..].trim();
        if rest.is_empty()
            || rest.eq_ignore_ascii_case("auto")
            || rest.eq_ignore_ascii_case("default")
        {
            return clean_pref;
        }
        return Some(rest.to_owned());
    }

    if trimmed
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case("acp/"))
    {
        return clean_pref;
    }

    Some(trimmed.to_owned())
}

fn try_acquire_brain_lease(
    surface_kind: PoolSurfaceKind,
    invocation_id: &str,
    prompt_bytes: u64,
) -> Result<SurfaceLeaseGuard, SurfaceLeaseDenied> {
    let fabric = FabricRegistry::open_default().map_err(SurfaceLeaseDenied::RegistryError)?;
    fabric.try_acquire_surface_lease(
        surface_kind,
        SurfaceLaneKind::BrainAcp,
        &format!("brain:{invocation_id}:prompt_bytes={prompt_bytes}"),
        ACP_BRAIN_LEASE_TTL_SECS,
    )
}

fn is_custom_non_decision_schema(schema: &Value) -> bool {
    if schema == &json_object_schema() {
        return false;
    }
    schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|props| !props.contains_key("invocation") || !props.contains_key("version"))
}

fn summarize_output_schema_constraints(schema: &Value) -> Option<String> {
    if schema == &json_object_schema() {
        return None;
    }
    let mut lines: Vec<String> = Vec::new();
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        let keys: Vec<&str> = required.iter().filter_map(Value::as_str).collect();
        if !keys.is_empty() {
            lines.push(format!("Required top-level keys: {}", keys.join(", ")));
        }
    }
    let mut nm_has_activate = false;
    let mut nm_has_rollback = false;
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        if let Some(ver) = props.get("version") {
            if let Some(c) = ver.get("const").and_then(Value::as_u64) {
                lines.push(format!("`version` MUST be {c}."));
            } else if let (Some(min), Some(max)) = (
                ver.get("minimum").and_then(Value::as_u64),
                ver.get("maximum").and_then(Value::as_u64),
            ) {
                if min == max {
                    lines.push(format!("`version` MUST be {min}."));
                }
            }
        }
        if let Some(inv_const) = props
            .get("invocation")
            .and_then(|v| v.get("const"))
            .and_then(Value::as_str)
        {
            lines.push(format!("`invocation` MUST be `{inv_const}`."));
        }
        if let Some(next_model) = props.get("next_model") {
            let nm_str = next_model.to_string();
            nm_has_activate = nm_str.contains("\"activate\"");
            nm_has_rollback = nm_str.contains("\"rollback\"");
        }
    }
    let compact = serde_json::to_string(schema).unwrap_or_default();
    let has_initialize = compact.contains("\"persona.initialize\"");
    let is_birth_activate = nm_has_activate && !nm_has_rollback;
    if is_birth_activate && has_initialize {
        lines.push(
            "Beat 2 adoption gate: if candidate is faithful, adopt operation-free (`operations: []`, `reply: null`, `next_model: {\"kind\":\"activate\",\"candidate\":\"candidate:<id>@1\",\"expected_model\":null,\"reason\":\"...\"}`); only if saturated or unfaithful, repair it with one `persona.initialize` operation and `next_model: {\"kind\":\"preserve\"}`."
                .to_owned(),
        );
    } else if is_birth_activate {
        lines.push(
            "Beat 2 activation requirement: `next_model.kind` MUST be `\"activate\"` with `operations: []` and `expected_model: null`."
                .to_owned(),
        );
    } else if has_initialize {
        lines.push(
            "Beat 1 birth requirement: include a `persona.initialize` operation in `operations` with `next_model: {\"kind\":\"preserve\"}`, `maintenance: {\"kind\":\"detailed\",\"character\":{\"kind\":\"change\",\"reason\":\"...\"}}`, and `reply: null`."
                .to_owned(),
        );
    } else if compact.contains("\"activate\"")
        && !compact.contains("\"keep\"")
        && !compact.contains("\"rollback\"")
    {
        lines.push(
            "Beat 2 activation requirement: set `next_model.kind` to `\"activate\"`.".to_owned(),
        );
    }
    if !compact.is_empty() && compact.len() <= 3072 {
        lines.push(format!("Exact JSON Schema: {compact}"));
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn build_stateless_acp_prompt(request: &ProviderRequest) -> Result<String, Failure> {
    let (system_contract, snapshot_body) = match request.reusable_prefix_bytes {
        Some(boundary) => {
            if boundary == 0
                || boundary >= request.prompt.len()
                || !request.prompt.is_char_boundary(boundary)
            {
                return Err(Failure::Configuration);
            }
            request.prompt.split_at(boundary)
        }
        None => ("", request.prompt.as_str()),
    };

    let custom_schema = is_custom_non_decision_schema(&request.output_schema);
    let header = if custom_schema {
        "You are executing a single stateless AI Personas JSON response turn. \
         Do NOT call any tools, shell commands, or file operations. \
         Reply with ONLY ONE raw single-line JSON object matching the required output schema below, \
         with no markdown fences and no extra prose."
            .to_owned()
    } else {
        format!(
            "You are executing a single stateless AI Personas DecisionV5 cognitive turn. \
             Do NOT call any tools, shell commands, or file operations. \
             Reply with ONLY ONE raw single-line JSON object matching DecisionV5 \
             (version=5, invocation=\"{}\"), with no markdown fences and no extra prose.",
            request.invocation_id
        )
    };

    let mut out = String::with_capacity(request.prompt.len() + 1280);
    out.push_str(&header);
    out.push_str(
        "\nRFC-8259 JSON escaping rule: inside every JSON string (including Markdown, LaTeX, \
         and Python snippets), always escape quotes as \\\" and backslashes as \\\\ \
         (never emit raw \\x27, \\infty, \\mathbb, or unescaped double quotes).",
    );
    if let Some(constraints) = summarize_output_schema_constraints(&request.output_schema) {
        out.push_str("\n\n[OUTPUT SCHEMA CONSTRAINTS]\n");
        out.push_str(&constraints);
    }
    if !system_contract.trim().is_empty() {
        out.push_str("\n\n[SYSTEM CONTRACT]\n");
        out.push_str(system_contract);
    }
    out.push_str("\n\n[TURN SNAPSHOT]\n");
    out.push_str(snapshot_body);
    if !custom_schema {
        out.push_str(
            "\n\nReminder: reply ONLY with 1 raw JSON object having ONLY the 10 DecisionV5 keys \
             (version=5, invocation, work, operations, maintenance:{\"kind\":...}, \
             next_model:{\"kind\":...}, next_context, continuation:{\"kind\":...}, reply, \
             reply_to) — no Markdown prose and no host tool calls.",
        );
    }
    Ok(out)
}

fn parse_data_image_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (mime, b64) = rest.split_once(";base64,")?;
    if mime.is_empty() || b64.is_empty() {
        return None;
    }
    Some((mime, b64))
}

fn build_acp_prompt_blocks(framed_prompt: &str, images: &[ImageInput]) -> Result<Vec<Value>, Failure> {
    let mut blocks = Vec::with_capacity(1 + images.len());
    blocks.push(json!({
        "type": "text",
        "text": framed_prompt,
    }));
    for img in images {
        let (mime, b64) = parse_data_image_url(&img.image_url).ok_or(Failure::Configuration)?;
        blocks.push(json!({
            "type": "image",
            "data": b64,
            "mimeType": mime,
        }));
    }
    Ok(blocks)
}

/// Find the end index (inclusive) of a balanced JSON object starting at `start` (`bytes[start] == b'{'`),
/// respecting JSON strings and backslash escapes.
fn find_balanced_json_object_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn strip_optional_think_and_fence(raw: &str) -> &str {
    let mut s = raw.trim();
    while let Some(rest) = s.strip_prefix("<think>") {
        if let Some(end) = rest.find("</think>") {
            s = rest[end + "</think>".len()..].trim();
        } else {
            break;
        }
    }
    if let Some(after_open) = s.strip_prefix("```") {
        if let Some((first_line, body)) = after_open.split_once('\n') {
            let tag = first_line.trim();
            if tag.is_empty()
                || tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                let mut offset = 0usize;
                while offset < body.len() {
                    let line_end_rel = body[offset..].find('\n');
                    let line = match line_end_rel {
                        Some(rel) => &body[offset..offset + rel],
                        None => &body[offset..],
                    };
                    let next_offset = match line_end_rel {
                        Some(rel) => offset + rel + 1,
                        None => body.len(),
                    };
                    if line.trim() == "```" {
                        if body[next_offset..].trim().is_empty() {
                            return body[..offset].trim();
                        }
                        return s;
                    }
                    offset = next_offset;
                }
                if let Some(inner) = body.strip_suffix("```") {
                    if !inner.contains("```") {
                        return inner.trim();
                    }
                }
                return s;
            }
        }
        if let Some(inner) = after_open.strip_suffix("```") {
            if !inner.contains("```") {
                return inner.trim();
            }
        }
    }
    s
}

fn looks_like_json_object_start(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('{') else {
        return false;
    };
    matches!(
        rest.trim_start_matches(|c: char| c.is_ascii_whitespace())
            .as_bytes()
            .first(),
        Some(b'"' | b'}')
    )
}

/// Deterministic RFC-8259 invalid-escape normalization inside JSON string literals.
///
/// Only intended as a fallback when `serde_json::from_str` fails on a balanced `{...}`
/// candidate. Inside JSON strings, any `\` followed by a byte NOT in the RFC-8259 escape
/// set (`\\`, `\"`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`) and NOT a valid `\uXXXX` (4 ASCII
/// hex digits) has its backslash escaped (`\\`). Never guesses or mutates unescaped `"`.
fn repair_invalid_json_string_escapes(
    raw: &str,
    prefer_decision: bool,
) -> Option<(String, usize)> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + 16);
    let mut in_string = false;
    let mut fixes = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if !in_string {
            out.push(b);
            if b == b'"' {
                in_string = true;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                in_string = false;
                out.push(b'"');
                i += 1;
            }
            b'\\' => match bytes.get(i + 1).copied() {
                Some(next @ (b'\\' | b'"' | b'/' | b'b' | b'f' | b'n' | b'r' | b't')) => {
                    out.push(b'\\');
                    out.push(next);
                    i += 2;
                }
                Some(b'u')
                    if i + 6 <= bytes.len()
                        && bytes[i + 2..i + 6].iter().all(u8::is_ascii_hexdigit) =>
                {
                    out.extend_from_slice(&bytes[i..i + 6]);
                    i += 6;
                }
                Some(_) => {
                    out.push(b'\\');
                    out.push(b'\\');
                    fixes += 1;
                    i += 1;
                }
                None => {
                    out.push(b'\\');
                    i += 1;
                }
            },
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }

    if fixes == 0 {
        return None;
    }
    let repaired = String::from_utf8(out).ok()?;
    let val: Value = serde_json::from_str(&repaired).ok()?;
    let obj = val.as_object()?;
    if prefer_decision && !(obj.contains_key("version") || obj.contains_key("invocation")) {
        return None;
    }
    Some((repaired, fixes))
}

fn select_json_candidate(candidates: Vec<(String, Value)>, prefer_decision: bool) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    if prefer_decision {
        if let Some((slice, _)) = candidates
            .iter()
            .rev()
            .find(|(_, v)| v.get("version").is_some() && v.get("invocation").is_some())
        {
            return Some(slice.clone());
        }
        if let Some((slice, _)) = candidates
            .iter()
            .rev()
            .find(|(_, v)| v.get("version").is_some() || v.get("invocation").is_some())
        {
            return Some(slice.clone());
        }
        return None;
    }
    candidates.into_iter().next_back().map(|(slice, _)| slice)
}

fn extract_prose_fenced_json_candidate(cleaned: &str, prefer_decision: bool) -> Option<String> {
    let mut fenced_candidates: Vec<(String, Value)> = Vec::new();
    let mut offset = 0usize;

    while offset < cleaned.len() {
        let line_end_rel = cleaned[offset..].find('\n');
        let line = match line_end_rel {
            Some(rel) => &cleaned[offset..offset + rel],
            None => &cleaned[offset..],
        };
        let next_offset = match line_end_rel {
            Some(rel) => offset + rel + 1,
            None => cleaned.len(),
        };

        let line_trimmed = line.trim();
        if let Some(tag) = line_trimmed.strip_prefix("```") {
            let tag = tag.trim();
            if (tag.is_empty() || tag.eq_ignore_ascii_case("json")) && next_offset < cleaned.len() {
                let after_open = &cleaned[next_offset..];
                let trimmed_body = after_open.trim_start();
                let ws_len = after_open.len() - trimmed_body.len();
                let body_abs_start = next_offset + ws_len;
                if trimmed_body.starts_with('{') {
                    if let Some(end) = find_balanced_json_object_end(trimmed_body.as_bytes(), 0) {
                        let after_obj = &trimmed_body[end + 1..];
                        let after_obj_trimmed = after_obj.trim_start();
                        if after_obj_trimmed.starts_with("```") {
                            let slice = &trimmed_body[..=end];
                            if let Ok(val) = serde_json::from_str::<Value>(slice) {
                                if val.is_object() {
                                    fenced_candidates.push((slice.to_owned(), val));
                                }
                            } else if let Some((repaired, _)) =
                                repair_invalid_json_string_escapes(slice, prefer_decision)
                            {
                                if let Ok(val) = serde_json::from_str::<Value>(&repaired) {
                                    if val.is_object() {
                                        fenced_candidates.push((repaired, val));
                                    }
                                }
                            }
                            let close_ws = after_obj.len() - after_obj_trimmed.len();
                            let close_abs = body_abs_start + end + 1 + close_ws + 3;
                            offset = cleaned[close_abs..]
                                .find('\n')
                                .map_or(cleaned.len(), |rel| close_abs + rel + 1);
                            continue;
                        }
                    }
                }
            }
        }
        offset = next_offset;
    }

    select_json_candidate(fenced_candidates, prefer_decision)
}

/// Extract the outermost balanced JSON object from an ACP agent's final response text.
///
/// Strips optional `<think>...</think>` blocks and markdown fences, checks prose-surrounded
/// fenced JSON blocks, scans for top-level balanced `{...}` objects while respecting nested
/// JSON strings and escaped braces (never descending into malformed or truncated envelopes),
/// deterministically heals RFC-8259 invalid string escapes when needed, requires `"version"` /
/// `"invocation"` when `prefer_decision` is true, and falls back to trimmed text otherwise.
pub fn extract_json_object_from_acp_text(raw: &str, prefer_decision: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let cleaned = strip_optional_think_and_fence(trimmed);
    if cleaned.starts_with('{')
        && serde_json::from_str::<Value>(cleaned).is_ok_and(|v| v.is_object())
    {
        return cleaned.to_owned();
    }

    if !looks_like_json_object_start(cleaned) {
        if let Some(fenced) = extract_prose_fenced_json_candidate(cleaned, prefer_decision) {
            return fenced;
        }
    }

    const MAX_JSON_CANDIDATE_PROBES: usize = 64;
    let bytes = cleaned.as_bytes();
    let mut candidates: Vec<(String, Value)> = Vec::new();
    let mut pos = 0usize;
    let mut probes = 0usize;
    while pos < bytes.len() && probes < MAX_JSON_CANDIDATE_PROBES {
        let Some(rel) = bytes[pos..].iter().position(|&b| b == b'{') else {
            break;
        };
        let start = pos + rel;
        if !looks_like_json_object_start(&cleaned[start..]) {
            pos = start + 1;
            continue;
        }
        probes += 1;
        if let Some(end) = find_balanced_json_object_end(bytes, start) {
            let severed_by_extra_brace = end + 1 < bytes.len()
                && cleaned[end + 1..]
                    .trim_start()
                    .starts_with([',', '}']);
            if !severed_by_extra_brace {
                let slice = &cleaned[start..=end];
                if let Ok(val) = serde_json::from_str::<Value>(slice) {
                    if val.is_object() {
                        candidates.push((slice.to_owned(), val));
                    }
                } else if prefer_decision || (start == 0 && end + 1 == bytes.len()) {
                    if let Some((repaired, _)) =
                        repair_invalid_json_string_escapes(slice, prefer_decision)
                    {
                        if let Ok(val) = serde_json::from_str::<Value>(&repaired) {
                            if val.is_object() {
                                candidates.push((repaired, val));
                            }
                        }
                    }
                }
            }
            pos = end + 1;
        } else {
            break;
        }
    }

    select_json_candidate(candidates, prefer_decision).unwrap_or_else(|| cleaned.to_owned())
}

fn check_acp_brain_outcome_terminal(
    outcome: &AcpPromptOutcome,
) -> Result<(), (&'static str, String)> {
    let stop_reason = outcome
        .result
        .get("stopReason")
        .or_else(|| outcome.result.get("stop_reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if outcome
        .result
        .get("timed_out")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let sr = stop_reason.unwrap_or("timed_out");
        return Err((
            "timeout",
            format!("ACP prompt timed out before end_turn (stopReason={sr})"),
        ));
    }

    if let Some(sr) = stop_reason {
        let low = sr.to_ascii_lowercase();
        match low.as_str() {
            "cancelled" | "canceled" => {
                return Err((
                    "cancelled",
                    format!("ACP prompt incomplete turn before end_turn (stopReason={sr})"),
                ));
            }
            "timeout" | "timed_out" => {
                return Err((
                    "timeout",
                    format!("ACP prompt timed out before end_turn (stopReason={sr})"),
                ));
            }
            "refusal"
            | "error"
            | "max_tokens"
            | "max_turn_requests"
            | "length"
            | "content_filter"
            | "interrupted"
            | "tool_use" => {
                return Err((
                    "failed",
                    format!("ACP prompt incomplete turn before end_turn (stopReason={sr})"),
                ));
            }
            _ => {}
        }
    }

    Ok(())
}

fn extract_reported_acp_usage(outcome: &AcpPromptOutcome) -> Option<Usage> {
    let mut usage = Usage::default();
    let mut saw_any = false;

    let mut apply_obj = |obj: &Value| {
        if let Some(n) = obj
            .get("inputTokens")
            .or_else(|| obj.get("input_tokens"))
            .or_else(|| obj.get("prompt_tokens"))
            .or_else(|| obj.get("promptTokenCount"))
            .and_then(Value::as_u64)
        {
            usage.input_tokens = Some(n);
            saw_any = true;
        }
        if let Some(n) = obj
            .get("cachedInputTokens")
            .or_else(|| obj.get("cached_input_tokens"))
            .or_else(|| obj.get("cachedContentTokenCount"))
            .and_then(Value::as_u64)
        {
            usage.cached_input_tokens = Some(n);
            saw_any = true;
        }
        if let Some(n) = obj
            .get("outputTokens")
            .or_else(|| obj.get("output_tokens"))
            .or_else(|| obj.get("completion_tokens"))
            .or_else(|| obj.get("candidatesTokenCount"))
            .and_then(Value::as_u64)
        {
            usage.output_tokens = Some(n);
            saw_any = true;
        }
        if let Some(n) = obj
            .get("reasoningTokens")
            .or_else(|| obj.get("reasoning_tokens"))
            .or_else(|| obj.get("thoughtsTokenCount"))
            .and_then(Value::as_u64)
        {
            usage.reasoning_tokens = Some(n);
            saw_any = true;
        }
        if let Some(n) = obj
            .get("totalTokens")
            .or_else(|| obj.get("total_tokens"))
            .or_else(|| obj.get("totalTokenCount"))
            .and_then(Value::as_u64)
        {
            usage.total_tokens = Some(n);
            saw_any = true;
        }
    };

    for notif in &outcome.notifications {
        let su = notif
            .pointer("/params/update/sessionUpdate")
            .or_else(|| notif.pointer("/params/update/session_update"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if su == "usage_update" {
            if let Some(u) = notif.pointer("/params/update") {
                apply_obj(u);
                if let Some(nested) = u.get("usage") {
                    apply_obj(nested);
                }
            }
        }
    }

    if let Some(u) = outcome.result.get("usage") {
        apply_obj(u);
    }
    if let Some(u) = outcome.result.pointer("/_meta/usage") {
        apply_obj(u);
    }
    if let Some(arr) = outcome
        .result
        .pointer("/_meta/quota/model_usage")
        .and_then(Value::as_array)
    {
        if let Some(first) = arr.first() {
            apply_obj(first);
            if let Some(tokens) = first.get("tokens") {
                apply_obj(tokens);
            }
        }
    }

    if !saw_any {
        return None;
    }
    if usage.total_tokens.is_none() {
        if let (Some(i), Some(o)) = (usage.input_tokens, usage.output_tokens) {
            usage.total_tokens = i.checked_add(o);
        }
    }
    Some(usage)
}

fn sanitize_model_component(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        "default".to_owned()
    } else {
        cleaned
    }
}

fn format_acp_reported_model(agent_id: &str, resolved_model: Option<&str>) -> String {
    let clean_agent = sanitize_model_component(agent_id);
    let clean_model = sanitize_model_component(resolved_model.unwrap_or("default"));
    format!("acp/{clean_agent}:{clean_model}")
}

fn classify_acp_failure(err: &str) -> (Failure, &'static str) {
    let low = err.to_ascii_lowercase();
    if detect_abuse_or_tos_signal(extract_acp_http_status(err), err).is_some() {
        (Failure::RemoteFailure, "acp_abuse_or_tos_breaker")
    } else if low.contains("timed out")
        || low.contains("stalled")
        || low.contains("incomplete turn")
        || low.contains("stopreason=cancelled")
        || low.contains("stopreason=canceled")
        || low.contains("stopreason=refusal")
        || low.contains("stopreason=error")
        || low.contains("stopreason=max_tokens")
        || low.contains("stopreason=max_turn_requests")
    {
        (Failure::Timeout, "acp_timeout_or_stall")
    } else if low.contains("cancelled") {
        (Failure::Cancelled, "acp_cancelled")
    } else if low.contains("image prompt capability") {
        (Failure::RemoteFailure, "acp_image_capability_unsupported")
    } else if low.contains("failed to spawn") {
        (Failure::Network, "acp_spawn_failed")
    } else if low.contains("closed stdout") || low.contains("empty final") {
        (Failure::Protocol, "acp_empty_or_eof")
    } else if low.contains("exceeded maximum carrier output size") {
        (Failure::Protocol, "acp_oversized_output")
    } else if low.contains("non-json")
        || low.contains("non_json")
        || low.contains("malformed decisionv5 json")
        || low.contains("malformed_decision_json")
    {
        (Failure::Protocol, "acp_non_json_output")
    } else {
        (Failure::RemoteFailure, "acp_rpc_failed")
    }
}

pub(super) fn prepare_acp_call(
    settings: &DirectSettings,
    configuration_sha256: &str,
    request: ProviderRequest,
    working_directory: Option<PathBuf>,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn PreparedCall>, ProviderError> {
    let prepare = || -> Result<AcpPreparedCall, Failure> {
        if settings.mode != AccessMode::Acp {
            return Err(Failure::Configuration);
        }
        if request.prompt.trim().is_empty()
            || !identifier(&request.invocation_id)
            || !request.images.iter().all(ImageInput::is_data_image)
        {
            return Err(Failure::Configuration);
        }
        let (schema_len, schema_sha256) = schema_len_and_digest(&request.output_schema)?;
        let framed_prompt = build_stateless_acp_prompt(&request)?;
        let prompt_blocks = build_acp_prompt_blocks(&framed_prompt, &request.images)?;
        let profile = settings.mode.wire_profile();

        let request_payload = encoded(&json!({
            "transport_profile": profile.id,
            "acp_agent": settings.acp_agent,
            "model": settings.model,
            "effort": settings.effort,
            "invocation_id": request.invocation_id,
            "prompt_blocks": prompt_blocks,
        }))?;

        let audit = RequestAudit {
            invocation_id: request.invocation_id.clone(),
            prompt_sha256: digest(request.prompt.as_bytes()),
            prompt_bytes: request.prompt.len() as u64,
            reusable_prefix_bytes: request.reusable_prefix_bytes,
            stable_user_prefix_bytes: request.stable_user_prefix_bytes,
            user_checkpoint_boundaries: request.user_checkpoint_boundaries.clone(),
            prompt_cache_key: None,
            preferred_slot_id: None,
            input_history: request
                .input_history
                .as_ref()
                .map(InputHistory::metadata)
                .transpose()?,
            schema_sha256,
            schema_bytes: schema_len,
            instructions_sha256: digest(profile.instructions.as_bytes()),
            request_sha256: digest(&request_payload),
            request_bytes: request_payload.len() as u64,
            configuration_sha256: configuration_sha256.to_owned(),
            transport_profile: profile.id.to_owned(),
            max_output_tokens: settings.max_output_tokens,
            temperature: None,
            presence_penalty: None,
            wire_reasoning_effort: None,
            enable_thinking: None,
            server_reasoning_budget: None,
            account_sha256: Some(settings.evidence.account_sha256.clone()),
            image_inputs: request.images.iter().map(ImageInput::audit).collect(),
        };

        Ok(AcpPreparedCall {
            settings: settings.clone(),
            audit,
            prompt_blocks,
            prefer_decision_json: !is_custom_non_decision_schema(&request.output_schema),
            working_directory,
            clock,
        })
    };

    prepare()
        .map(|call| Box::new(call) as Box<dyn PreparedCall>)
        .map_err(ProviderError::Rejected)
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl AbortOnDrop {
    fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct AcpPreparedCall {
    settings: DirectSettings,
    audit: RequestAudit,
    prompt_blocks: Vec<Value>,
    prefer_decision_json: bool,
    working_directory: Option<PathBuf>,
    clock: Arc<dyn Clock>,
}

impl PreparedCall for AcpPreparedCall {
    fn audit(&self) -> &RequestAudit {
        &self.audit
    }

    fn cancel(self: Box<Self>) -> Result<(), ProviderError> {
        Ok(())
    }

    fn dispatch(
        self: Box<Self>,
        cancellation: Cancellation,
    ) -> BoxFuture<'static, Result<ProviderOutput, ProviderError>> {
        self.dispatch_guarded(cancellation, None)
    }

    fn dispatch_with_intake_deadline(
        self: Box<Self>,
        cancellation: Cancellation,
        expires_at_unix: i64,
    ) -> BoxFuture<'static, Result<ProviderOutput, ProviderError>> {
        self.dispatch_guarded(cancellation, Some(expires_at_unix))
    }
}

impl AcpPreparedCall {
    fn dispatch_guarded(
        self: Box<Self>,
        cancellation: Cancellation,
        intake_expires_at_unix: Option<i64>,
    ) -> BoxFuture<'static, Result<ProviderOutput, ProviderError>> {
        Box::pin(async move {
            let AcpPreparedCall {
                settings,
                audit,
                prompt_blocks,
                prefer_decision_json,
                working_directory,
                clock,
            } = *self;

            let mut receipt = AttemptReceipt::new(audit.clone());
            receipt.requested_model = Some(settings.model.clone());
            receipt.intake_expires_at_unix = intake_expires_at_unix;
            let started = tokio::time::Instant::now();

            let intake_guard = intake_expires_at_unix
                .map(|deadline| Arc::new(IntakeLaunchGuard::new(deadline, clock)));

            if cancellation.is_cancelled() {
                receipt.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                return Err(attempt_error(Failure::Cancelled, receipt));
            }

            let plan = plan_acp_brain_candidates(settings.acp_agent.as_deref(), audit.prompt_bytes);
            if plan.matched_installed_count == 0 {
                let wanted = settings.acp_agent.as_deref().unwrap_or("auto");
                receipt.stream_diagnostic = Some(StreamDiagnostic::new(
                    "acp_discovery",
                    None,
                    "acp_agent_unavailable",
                ));
                receipt.stream_progress = Some(json!({
                    "profile": "provider-stream-progress-v1",
                    "wire": "acp_stdio",
                    "response_completed": false,
                    "requested_agent": wanted,
                    "error": format!("no installed StdioAcp agent matched `{wanted}`"),
                }));
                receipt.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                return Err(attempt_error(Failure::ModelUnavailable, receipt));
            }

            if plan.eligible.is_empty() {
                let wanted = settings.acp_agent.as_deref().unwrap_or("auto");
                receipt.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                if plan.all_require_manual_reset {
                    receipt.reported_terminal_status = Some(ReportedTerminalStatus::Failed);
                    receipt.stream_diagnostic = Some(StreamDiagnostic::new(
                        "acp_safety",
                        None,
                        "acp_circuit_breaker_open",
                    ));
                    receipt.stream_progress = Some(json!({
                        "profile": "provider-stream-progress-v1",
                        "wire": "acp_stdio",
                        "response_completed": false,
                        "requested_agent": wanted,
                        "error": "All installed ACP harnesses have an open abuse/ToS circuit breaker requiring manual operator reset in Studio.",
                        "excluded": plan.exclusion_reasons,
                    }));
                    return Err(attempt_error(Failure::RemoteFailure, receipt));
                }
                if plan.all_disabled {
                    receipt.reported_terminal_status = Some(ReportedTerminalStatus::Failed);
                    receipt.stream_diagnostic = Some(StreamDiagnostic::new(
                        "acp_safety",
                        None,
                        "acp_all_surfaces_disabled",
                    ));
                    receipt.stream_progress = Some(json!({
                        "profile": "provider-stream-progress-v1",
                        "wire": "acp_stdio",
                        "response_completed": false,
                        "requested_agent": wanted,
                        "error": "All installed ACP harnesses are explicitly disabled in Studio preferences.",
                        "excluded": plan.exclusion_reasons,
                    }));
                    return Err(attempt_error(Failure::RemoteFailure, receipt));
                }

                // All matched harnesses are cooling down or over rolling velocity caps:
                // spawn ZERO subprocesses and return a clean retriable 429 with
                // `reported_terminal_status = None` so `recovery::schedule()` schedules
                // a single wakeup at `earliest_retry_unix`.
                let now_unix = acp_now_unix_ms() / 1000;
                let wait_secs = plan
                    .earliest_retry_unix
                    .map(|ts| ts.saturating_sub(now_unix).max(1))
                    .unwrap_or(60)
                    .clamp(1, 86_400);
                receipt.http_status = Some(429);
                receipt.http_diagnostic = None;
                receipt.event_count = 0;
                receipt.reported_terminal_status = None;
                receipt.rate_limit = Some(RateLimitDiagnostic {
                    retry_after_seconds: Some(wait_secs),
                    ..Default::default()
                });
                receipt.stream_diagnostic = Some(StreamDiagnostic::new(
                    "acp_safety",
                    None,
                    "acp_all_surfaces_cooling",
                ));
                receipt.stream_progress = Some(json!({
                    "profile": "provider-stream-progress-v1",
                    "wire": "acp_stdio",
                    "response_completed": false,
                    "requested_agent": wanted,
                    "earliest_retry_unix": plan.earliest_retry_unix,
                    "retry_after_seconds": wait_secs,
                    "error": format!(
                        "All installed ACP harnesses are cooling down or at velocity capacity; retrying after {wait_secs}s."
                    ),
                    "excluded": plan.exclusion_reasons,
                }));
                return Err(attempt_error(Failure::HttpStatus, receipt));
            }

            if let Some(guard) = &intake_guard {
                if let Err(failure) = guard.begin_launch() {
                    receipt.intake_prelaunch_checked_at_unix = guard.checked_at_unix();
                    receipt.dispatch_may_have_begun =
                        receipt.intake_prelaunch_checked_at_unix.is_some();
                    receipt.elapsed_ms =
                        started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    return Err(attempt_error(failure, receipt));
                }
                receipt.intake_prelaunch_checked_at_unix = guard.checked_at_unix();
                receipt.dispatch_may_have_begun =
                    receipt.intake_prelaunch_checked_at_unix.is_some();
            } else {
                receipt.dispatch_may_have_begun = true;
            }
            receipt.remote_effects_and_charges_may_remain = receipt.dispatch_may_have_begun;

            // Isolate stateless toolless brain turns in a dedicated empty temporary directory
            // so ACP harnesses never see or scan live workspace files as `cwd`.
            let _ = working_directory;
            let isolated_tempdir = tempfile::Builder::new()
                .prefix("ai-personas-acp-brain-")
                .tempdir()
                .ok();
            let workdir = isolated_tempdir
                .as_ref()
                .map(|dir| dir.path().to_path_buf())
                .unwrap_or_else(std::env::temp_dir);

            // Bridge `Cancellation` into `StdioAcpSessionConfig.cancel_flag`, auto-aborted on drop.
            let cancel_flag = Arc::new(AtomicBool::new(cancellation.is_cancelled()));
            let cancel_watcher = AbortOnDrop({
                let c = cancellation.clone();
                let f = Arc::clone(&cancel_flag);
                tokio::spawn(async move {
                    c.cancelled().await;
                    f.store(true, Ordering::Relaxed);
                })
            });

            let mut public_reply = cancellation
                .reply
                .as_ref()
                .and_then(|reply| reply.bind(&audit.invocation_id, &settings.effort));

            let requested_effort = (!settings.effort.eq_ignore_ascii_case("default")
                && !settings.effort.trim().is_empty())
            .then_some(settings.effort.as_str());

            let candidates = plan.eligible;
            let candidate_tiers = plan.candidate_tiers;
            let plan_exclusion_reasons = plan.exclusion_reasons;
            let has_cooling_plan_peer = plan.earliest_retry_unix.is_some();
            let mut attempted_agents: Vec<Value> = Vec::new();
            let mut last_error: Option<String> = None;
            let mut runtime_earliest_retry: Option<u64> = plan.earliest_retry_unix;
            let mut saw_retriable_throttle = false;
            let mut saw_local_busy_fallback = false;
            let mut saw_local_busy_healthy_peer = false;
            let mut saw_non_throttle_failure = false;
            let mut saw_output_format_failure = false;
            let mut saw_hard_non_output_failure = false;
            let mut saw_manual_reset_breaker = false;
            let mut non_breaker_outcomes: usize = 0;
            let mut spawned_count: usize = 0;

            // Pass 0 tries immediately-acquirable healthy candidates in load-balanced spread
            // order and defers any candidate hitting `LaunchSpacingWait` when an equal/better
            // tier peer (or reliable overflow beyond 5s wait) can run immediately. Pass 1 sleeps
            // only for the remaining monotonic deadline (up to 5s, honoring cancellation) and
            // retries acquire once.
            let mut deferred_spacing: Vec<(usize, AcpAgentDescriptor, tokio::time::Instant)> =
                Vec::new();

            'outer: for pass in 0..2 {
                let pass_items: Vec<(usize, AcpAgentDescriptor, Option<tokio::time::Instant>)> =
                    if pass == 0 {
                        candidates
                            .iter()
                            .cloned()
                            .enumerate()
                            .map(|(i, a)| (i, a, None))
                            .collect()
                    } else {
                        if deferred_spacing.is_empty() {
                            break;
                        }
                        deferred_spacing.sort_by_key(|(_, _, deadline)| *deadline);
                        deferred_spacing
                            .drain(..)
                            .map(|(orig_idx, agent, deadline)| (orig_idx, agent, Some(deadline)))
                            .collect()
                    };

                let pass_tiers: Vec<AcpCandidateRoutingTier> = pass_items
                    .iter()
                    .map(|(_, agent, _)| {
                        let key = agent.id.trim().to_ascii_lowercase();
                        candidate_tiers.get(&key).copied().unwrap_or_else(|| {
                            AcpCandidateRoutingTier::for_candidate(
                                &agent.id,
                                audit.prompt_bytes,
                                AcpOutputReliability::default(),
                            )
                        })
                    })
                    .collect();

                for (item_pos, (attempt_idx, agent, deferred_deadline)) in
                    pass_items.into_iter().enumerate()
                {
                    if cancellation.is_cancelled() || cancel_flag.load(Ordering::Relaxed) {
                        last_error = Some("ACP persona turn cancelled".to_owned());
                        break 'outer;
                    }

                    let current_tier = pass_tiers[item_pos];
                    let remaining_pass_tiers = &pass_tiers[item_pos + 1..];

                    if should_skip_opencode_large_prompt_overflow(
                        &agent.id,
                        audit.prompt_bytes,
                        &candidates,
                    ) {
                        attempted_agents.push(json!({
                            "agent": agent.id,
                            "status": "skipped_large_prompt_overflow",
                            "prompt_bytes": audit.prompt_bytes,
                            "threshold_bytes": ACP_BRAIN_OPENCODE_LARGE_PROMPT_BYTES,
                        }));
                        continue;
                    }

                    if should_skip_degraded_overflow_candidate(
                        current_tier,
                        audit.prompt_bytes,
                        saw_local_busy_healthy_peer,
                    ) {
                        attempted_agents.push(json!({
                            "agent": agent.id,
                            "status": "skipped_degraded_overflow",
                            "reliability_tier": current_tier.reliability_tier,
                            "prompt_size_tier": current_tier.prompt_size_tier,
                            "recent_samples": current_tier.output_reliability.recent_samples,
                            "recent_output_failures": current_tier.output_reliability.recent_output_failures,
                            "consecutive_output_failures": current_tier.output_reliability.consecutive_output_failures,
                            "prompt_bytes": audit.prompt_bytes,
                        }));
                        continue;
                    }

                    let surface_kind = parse_surface_kind(&agent.id);
                    let mut lease: Option<SurfaceLeaseGuard> = None;

                    if let Some(kind) = surface_kind {
                        if let Some(deadline) = deferred_deadline {
                            let remaining =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if !remaining.is_zero() {
                                tokio::select! {
                                    _ = cancellation.cancelled() => {
                                        last_error = Some("ACP persona turn cancelled".to_owned());
                                        break 'outer;
                                    }
                                    _ = tokio::time::sleep(remaining) => {}
                                }
                            }
                        }

                        match try_acquire_brain_lease(kind, &audit.invocation_id, audit.prompt_bytes) {
                            Ok(guard) => {
                                lease = Some(guard);
                            }
                            Err(SurfaceLeaseDenied::LaunchSpacingWait { wait_ms, .. }) => {
                                if should_defer_acp_launch_spacing(
                                    pass,
                                    current_tier,
                                    remaining_pass_tiers,
                                    wait_ms,
                                ) {
                                    let bounded_ms =
                                        wait_ms.clamp(10, ACP_BRAIN_MAX_SPACING_WAIT_MS);
                                    let deadline = tokio::time::Instant::now()
                                        + Duration::from_millis(bounded_ms);
                                    deferred_spacing.push((attempt_idx, agent, deadline));
                                    continue;
                                }
                                if deferred_deadline.is_none() {
                                    let sleep_ms =
                                        wait_ms.clamp(10, ACP_BRAIN_MAX_SPACING_WAIT_MS);
                                    tokio::select! {
                                        _ = cancellation.cancelled() => {
                                            last_error =
                                                Some("ACP persona turn cancelled".to_owned());
                                            break 'outer;
                                        }
                                        _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
                                    }
                                    match try_acquire_brain_lease(
                                        kind,
                                        &audit.invocation_id,
                                        audit.prompt_bytes,
                                    ) {
                                        Ok(guard) => {
                                            lease = Some(guard);
                                        }
                                        Err(retry_denied) => {
                                            let now_ms = acp_now_unix_ms();
                                            let now_unix = now_ms / 1000;
                                            let retry_at_unix = match &retry_denied {
                                                SurfaceLeaseDenied::LaunchSpacingWait {
                                                    wait_ms,
                                                    ..
                                                } => now_ms.saturating_add(*wait_ms).div_ceil(1000),
                                                SurfaceLeaseDenied::VelocityBudgetExhausted {
                                                    retry_after_ms,
                                                    ..
                                                } => now_ms
                                                    .saturating_add(*retry_after_ms)
                                                    .div_ceil(1000),
                                                SurfaceLeaseDenied::Cooldown {
                                                    reset_at_unix,
                                                    ..
                                                }
                                                | SurfaceLeaseDenied::CircuitOpen {
                                                    reset_at_unix,
                                                    ..
                                                } => *reset_at_unix,
                                                _ => now_unix.saturating_add(10),
                                            };
                                            if matches!(
                                                retry_denied,
                                                SurfaceLeaseDenied::CircuitOpen {
                                                    requires_manual_reset: true,
                                                    ..
                                                }
                                            ) {
                                                saw_manual_reset_breaker = true;
                                            } else {
                                                non_breaker_outcomes += 1;
                                                saw_retriable_throttle = true;
                                                if matches!(
                                                    retry_denied,
                                                    SurfaceLeaseDenied::ConcurrencyFull { .. }
                                                        | SurfaceLeaseDenied::LaunchSpacingWait { .. }
                                                ) {
                                                    saw_local_busy_fallback = true;
                                                    if current_tier.reliability_tier == 0 {
                                                        saw_local_busy_healthy_peer = true;
                                                    }
                                                }
                                                update_earliest_unix(
                                                    &mut runtime_earliest_retry,
                                                    Some(retry_at_unix),
                                                );
                                            }
                                            match &retry_denied {
                                                SurfaceLeaseDenied::VelocityBudgetExhausted {
                                                    window,
                                                    used,
                                                    limit,
                                                    retry_after_ms,
                                                    ..
                                                } => {
                                                    attempted_agents.push(json!({
                                                        "agent": agent.id,
                                                        "status": "velocity_budget_exhausted",
                                                        "window": window,
                                                        "used": used,
                                                        "limit": limit,
                                                        "retry_after_ms": retry_after_ms,
                                                    }));
                                                }
                                                _ => {
                                                    attempted_agents.push(json!({
                                                        "agent": agent.id,
                                                        "status": "lease_denied",
                                                        "detail": retry_denied.to_string(),
                                                    }));
                                                }
                                            }
                                            last_error = Some(retry_denied.to_string());
                                            continue;
                                        }
                                    }
                                } else {
                                    let now_ms = acp_now_unix_ms();
                                    non_breaker_outcomes += 1;
                                    saw_retriable_throttle = true;
                                    saw_local_busy_fallback = true;
                                    if current_tier.reliability_tier == 0 {
                                        saw_local_busy_healthy_peer = true;
                                    }
                                    update_earliest_unix(
                                        &mut runtime_earliest_retry,
                                        Some(now_ms.saturating_add(wait_ms).div_ceil(1000)),
                                    );
                                    attempted_agents.push(json!({
                                        "agent": agent.id,
                                        "status": "launch_spacing_wait",
                                        "wait_ms": wait_ms,
                                    }));
                                    last_error = Some(format!(
                                        "ACP surface `{}` still in launch spacing ({wait_ms}ms)",
                                        agent.id
                                    ));
                                    continue;
                                }
                            }
                            Err(SurfaceLeaseDenied::ConcurrencyFull { active, max, .. }) => {
                                let now_unix = acp_now_unix_ms() / 1000;
                                non_breaker_outcomes += 1;
                                saw_retriable_throttle = true;
                                saw_local_busy_fallback = true;
                                if current_tier.reliability_tier == 0 {
                                    saw_local_busy_healthy_peer = true;
                                }
                                update_earliest_unix(
                                    &mut runtime_earliest_retry,
                                    Some(now_unix.saturating_add(10)),
                                );
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": "concurrency_full",
                                    "active": active,
                                    "max": max,
                                }));
                                last_error = Some(format!(
                                    "ACP surface `{}` concurrency full ({active}/{max})",
                                    agent.id
                                ));
                                continue;
                            }
                            Err(SurfaceLeaseDenied::VelocityBudgetExhausted {
                                window,
                                used,
                                limit,
                                retry_after_ms,
                                ..
                            }) => {
                                let retry_at_unix = acp_now_unix_ms()
                                    .saturating_add(retry_after_ms)
                                    .div_ceil(1000);
                                non_breaker_outcomes += 1;
                                saw_retriable_throttle = true;
                                update_earliest_unix(
                                    &mut runtime_earliest_retry,
                                    Some(retry_at_unix),
                                );
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": "velocity_budget_exhausted",
                                    "window": window,
                                    "used": used,
                                    "limit": limit,
                                    "retry_after_ms": retry_after_ms,
                                }));
                                last_error = Some(format!(
                                    "ACP surface `{}` {window} velocity cap reached ({used}/{limit})",
                                    agent.id
                                ));
                                continue;
                            }
                            Err(SurfaceLeaseDenied::Cooldown {
                                reset_at_unix,
                                reason,
                                ..
                            }) => {
                                non_breaker_outcomes += 1;
                                saw_retriable_throttle = true;
                                update_earliest_unix(
                                    &mut runtime_earliest_retry,
                                    Some(reset_at_unix),
                                );
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": "cooldown",
                                    "reset_at_unix": reset_at_unix,
                                    "reason": reason,
                                }));
                                last_error = Some(format!(
                                    "ACP surface `{}` cooling down until {reset_at_unix}: {reason}",
                                    agent.id
                                ));
                                continue;
                            }
                            Err(SurfaceLeaseDenied::CircuitOpen {
                                reset_at_unix,
                                requires_manual_reset,
                                reason,
                                ..
                            }) => {
                                if requires_manual_reset {
                                    saw_manual_reset_breaker = true;
                                } else {
                                    non_breaker_outcomes += 1;
                                    saw_retriable_throttle = true;
                                    update_earliest_unix(
                                        &mut runtime_earliest_retry,
                                        Some(reset_at_unix),
                                    );
                                }
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": "circuit_open",
                                    "reset_at_unix": reset_at_unix,
                                    "requires_manual_reset": requires_manual_reset,
                                    "reason": reason,
                                }));
                                last_error = Some(format!(
                                    "ACP surface `{}` circuit breaker open: {reason}",
                                    agent.id
                                ));
                                continue;
                            }
                            Err(SurfaceLeaseDenied::Disabled { .. }) => {
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": "disabled",
                                }));
                                continue;
                            }
                            Err(SurfaceLeaseDenied::RegistryError(reg_err)) => {
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": "lease_registry_unavailable",
                                    "detail": reg_err,
                                }));
                            }
                        }
                    }

                    if let Some(ref mut pr) = public_reply {
                        pr.unbind_item_buffered();
                        pr.flush();
                    }
                    if spawned_count > 0 {
                        cancellation.clear_live_preview();
                    }
                    spawned_count += 1;

                    let mut live_preview = public_reply::LivePreviewTracker::new();
                    let mut message_text = String::with_capacity(4096);
                    let mut message_text_truncated = false;
                    let mut reasoning_text = String::new();
                    let mut reasoning_text_truncated = false;
                    let mut json_tail_offset: Option<usize> = None;
                    let mut event_count: u64 = 0;
                    let mut bytes_observed: u64 = 0;
                    let mut active_model: Option<String> = None;

                    let fabric_preferred_model = FabricRegistry::open_default()
                        .ok()
                        .and_then(|fabric| fabric.preferred_surface_model(&agent.id));
                    let requested_model_for_candidate = resolve_acp_candidate_model(
                        &settings.model,
                        &agent.id,
                        attempt_idx,
                        fabric_preferred_model.as_deref(),
                    );

                    let has_fallback_candidate = !remaining_pass_tiers.is_empty()
                        || (pass == 0 && !deferred_spacing.is_empty());
                    let default_cfg = StdioAcpSessionConfig::default();
                    let (prompt_timeout_hard_cap, prompt_active_extension) =
                        if !has_fallback_candidate || !is_opencode_agent(&agent.id) {
                            (
                                Some(ACP_BRAIN_PROMPT_HARD_CAP),
                                ACP_BRAIN_PROMPT_ACTIVE_EXTENSION,
                            )
                        } else {
                            (None, default_cfg.prompt_active_extension)
                        };
                    let cfg = StdioAcpSessionConfig {
                        prompt_timeout: acp_brain_prompt_timeout_for_attempt(
                            &agent.id,
                            audit.prompt_bytes,
                            has_fallback_candidate,
                        ),
                        prompt_timeout_hard_cap,
                        prompt_active_extension,
                        first_progress_timeout: scaled_first_progress_timeout(audit.prompt_bytes),
                        idle_stream_timeout: ACP_BRAIN_IDLE_STREAM_TIMEOUT,
                        allow_fs_read: false,
                        permission_policy: AcpPermissionPolicy::DenyAll,
                        cancel_flag: Some(Arc::clone(&cancel_flag)),
                        ..default_cfg
                    };

                    let lease_renew = lease.as_ref().map(|g| Arc::new(g.renew_handle()));
                    let mut last_lease_heartbeat = tokio::time::Instant::now();

                    let run_result = {
                        let mut on_update = |notif: &Value| {
                            if is_acp_attempt_reset_notification(notif) {
                                message_text.clear();
                                message_text_truncated = false;
                                reasoning_text.clear();
                                reasoning_text_truncated = false;
                                json_tail_offset = None;
                                live_preview = public_reply::LivePreviewTracker::new();
                                if let Some(ref mut pr) = public_reply {
                                    pr.unbind_item_buffered();
                                    pr.flush();
                                }
                                cancellation.clear_live_preview();
                                return;
                            }
                            event_count = event_count.saturating_add(1);
                            let Some(chunk) = extract_acp_update_chunk(notif) else {
                                return;
                            };
                            if chunk.is_tool_status || chunk.text.is_empty() {
                                return;
                            }
                            if !chunk.text.trim().is_empty() {
                                if let Some(ref rh) = lease_renew {
                                    if last_lease_heartbeat.elapsed()
                                        >= ACP_BRAIN_LEASE_HEARTBEAT_INTERVAL
                                    {
                                        last_lease_heartbeat = tokio::time::Instant::now();
                                        let rh = Arc::clone(rh);
                                        tokio::task::spawn_blocking(move || {
                                            let _ = rh.heartbeat(ACP_BRAIN_LEASE_TTL_SECS);
                                        });
                                    }
                                }
                            }
                            let delta_len = chunk.text.len() as u64;
                            bytes_observed = bytes_observed.saturating_add(delta_len);
                            cancellation
                                .stream_bytes
                                .fetch_add(delta_len, Ordering::Relaxed);

                            if chunk.is_thought {
                                if !reasoning_text_truncated {
                                    if reasoning_text.len().saturating_add(chunk.text.len())
                                        <= sse::MAX_CARRIER_TEXT_BYTES
                                    {
                                        reasoning_text.push_str(&chunk.text);
                                    } else {
                                        reasoning_text_truncated = true;
                                    }
                                }
                                if json_tail_offset.is_none()
                                    && !public_reply
                                        .as_ref()
                                        .is_some_and(reply_progress::Projection::has_active_reply)
                                {
                                    live_preview.observe_reasoning(&cancellation, &reasoning_text);
                                }
                            } else {
                                if !message_text_truncated {
                                    if message_text.len().saturating_add(chunk.text.len())
                                        <= sse::MAX_CARRIER_TEXT_BYTES
                                    {
                                        message_text.push_str(&chunk.text);
                                    } else {
                                        message_text_truncated = true;
                                    }
                                }
                                if !reasoning_text.is_empty() {
                                    live_preview
                                        .capture_reasoning_tail(&cancellation, &reasoning_text);
                                }
                                let off = if let Some(off) = json_tail_offset {
                                    Some(off)
                                } else if let Some(tail) =
                                    chat_completions::streaming_carrier_json_tail(&message_text)
                                {
                                    let off = message_text.len() - tail.len();
                                    json_tail_offset = Some(off);
                                    Some(off)
                                } else {
                                    None
                                };
                                if let (false, Some(pr), Some(off)) =
                                    (message_text_truncated, &mut public_reply, off)
                                {
                                    pr.observe_item_buffered(0, &message_text[off..], false);
                                    pr.flush();
                                }
                                let has_active_reply = public_reply
                                    .as_ref()
                                    .is_some_and(reply_progress::Projection::has_active_reply);
                                if has_active_reply {
                                    live_preview.note_reply_streaming(&cancellation);
                                } else if let (false, Some(off)) = (message_text_truncated, off) {
                                    live_preview
                                        .observe_json(&cancellation, &message_text[off..]);
                                }
                            }
                        };
                        let mut on_model_active = |model_id: &str,
                                                   _model_name: Option<&str>,
                                                   all_models: &AcpSessionModels| {
                            crate::protocol::acp::cache_acp_models(&agent, all_models.clone());
                            active_model = Some(model_id.to_owned());
                        };

                        StdioAcpSession::run_single_turn_blocks_with_callbacks(
                            &agent,
                            &workdir,
                            None,
                            None,
                            requested_model_for_candidate.as_deref(),
                            requested_effort,
                            &prompt_blocks,
                            cfg,
                            &mut on_update,
                            &mut on_model_active,
                        )
                        .await
                    };

                    match run_result {
                        Ok(outcome) => {
                            if let Err((outcome_tag, err_msg)) =
                                check_acp_brain_outcome_terminal(&outcome)
                            {
                                receipt.stream_bytes_observed =
                                    receipt.stream_bytes_observed.max(bytes_observed);
                                receipt.event_count = receipt.event_count.max(event_count);
                                let lease_detail = format!(
                                    "{err_msg} (prompt_bytes={})",
                                    audit.prompt_bytes
                                );
                                if let Some(guard) = lease.take() {
                                    guard.complete(outcome_tag, None, Some(&lease_detail));
                                }
                                if let Ok(fabric) = FabricRegistry::open_default() {
                                    let _ = fabric.record_surface_outcome(
                                        &agent.id,
                                        None,
                                        SurfaceLaneKind::BrainAcp,
                                        Some(&err_msg),
                                        None,
                                        None,
                                    );
                                }
                                non_breaker_outcomes += 1;
                                saw_non_throttle_failure = true;
                                saw_hard_non_output_failure = true;
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": outcome_tag,
                                    "http_status": Value::Null,
                                    "retry_after_secs": Value::Null,
                                    "error": err_msg,
                                }));
                                last_error = Some(err_msg);
                                continue;
                            }

                            if message_text_truncated {
                                receipt.stream_bytes_observed =
                                    receipt.stream_bytes_observed.max(bytes_observed);
                                receipt.event_count = receipt.event_count.max(event_count);
                                let err_msg = format!(
                                    "ACP agent `{}` exceeded maximum carrier output size ({} bytes; prompt_bytes={})",
                                    agent.id,
                                    sse::MAX_CARRIER_TEXT_BYTES,
                                    audit.prompt_bytes
                                );
                                if let Some(guard) = lease.take() {
                                    guard.complete("oversized_output", Some(200), Some(&err_msg));
                                }
                                non_breaker_outcomes += 1;
                                saw_non_throttle_failure = true;
                                saw_output_format_failure = true;
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": "oversized_output",
                                    "stream_bytes_observed": bytes_observed,
                                    "max_carrier_bytes": sse::MAX_CARRIER_TEXT_BYTES,
                                    "prompt_bytes": audit.prompt_bytes,
                                }));
                                last_error = Some(err_msg);
                                continue;
                            }

                            let raw_final = if !message_text.trim().is_empty() {
                                message_text.clone()
                            } else {
                                extract_acp_result_fallback_text(&outcome.result)
                                    .unwrap_or_default()
                            };

                            if raw_final.trim().is_empty() {
                                receipt.stream_bytes_observed =
                                    receipt.stream_bytes_observed.max(bytes_observed);
                                receipt.event_count = receipt.event_count.max(event_count);
                                let err_msg = format!(
                                    "ACP agent `{}` exited with empty final text (reasoning-only or empty response; prompt_bytes={})",
                                    agent.id, audit.prompt_bytes
                                );
                                if let Some(guard) = lease.take() {
                                    guard.complete("empty_final_text", Some(200), Some(&err_msg));
                                }
                                non_breaker_outcomes += 1;
                                saw_non_throttle_failure = true;
                                saw_output_format_failure = true;
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": "empty_final_text",
                                    "reasoning_bytes": reasoning_text.len(),
                                    "prompt_bytes": audit.prompt_bytes,
                                }));
                                last_error = Some(err_msg);
                                continue;
                            }

                            let extracted = extract_json_object_from_acp_text(
                                &raw_final,
                                prefer_decision_json,
                            );
                            let serde_err = match serde_json::from_str::<Value>(&extracted) {
                                Ok(v) if v.is_object() => None,
                                Ok(_) => {
                                    Some("extracted JSON value is not a JSON object".to_owned())
                                }
                                Err(e) => Some(e.to_string()),
                            };
                            if let Some(serde_error) = serde_err {
                                receipt.stream_bytes_observed = receipt
                                    .stream_bytes_observed
                                    .max(bytes_observed.max(raw_final.len() as u64));
                                receipt.event_count = receipt.event_count.max(event_count);
                                let cleaned = strip_optional_think_and_fence(raw_final.trim());
                                let had_decision_prefix =
                                    cleaned.starts_with('{') && cleaned.contains("\"version\"");
                                let outcome_label = if had_decision_prefix {
                                    "malformed_decision_json"
                                } else {
                                    "non_json_output"
                                };
                                let err_msg = if had_decision_prefix {
                                    format!(
                                        "ACP agent `{}` returned malformed DecisionV5 JSON (prompt_bytes={}, raw_final_bytes={}): {}",
                                        agent.id,
                                        audit.prompt_bytes,
                                        raw_final.len(),
                                        serde_error
                                    )
                                } else {
                                    format!(
                                        "ACP agent `{}` returned non-JSON text (prompt_bytes={}, raw_final_bytes={}): {}",
                                        agent.id,
                                        audit.prompt_bytes,
                                        raw_final.len(),
                                        serde_error
                                    )
                                };
                                if let Some(guard) = lease.take() {
                                    guard.complete(outcome_label, Some(200), Some(&err_msg));
                                }
                                non_breaker_outcomes += 1;
                                saw_non_throttle_failure = true;
                                saw_output_format_failure = true;
                                attempted_agents.push(json!({
                                    "agent": agent.id,
                                    "status": outcome_label,
                                    "content_bytes": raw_final.len(),
                                    "raw_final_bytes": raw_final.len(),
                                    "had_decision_prefix": had_decision_prefix,
                                    "serde_error": serde_error,
                                    "prompt_bytes": audit.prompt_bytes,
                                }));
                                last_error = Some(err_msg);
                                continue;
                            }

                            if let Some(guard) = lease.take() {
                                guard.complete("succeeded", Some(200), None);
                            }
                            if let Ok(fabric) = FabricRegistry::open_default() {
                                let _ = fabric.record_surface_outcome(
                                    &agent.id,
                                    None,
                                    SurfaceLaneKind::BrainAcp,
                                    None,
                                    None,
                                    Some(200),
                                );
                            }

                            if let Some(ref mut pr) = public_reply {
                                pr.terminal(&extracted);
                            }

                            let resolved_model_raw = outcome
                                .resolved_model
                                .as_deref()
                                .or(active_model.as_deref())
                                .or(requested_model_for_candidate.as_deref())
                                .or_else(|| {
                                    let t = settings.model.trim();
                                    (!t.is_empty()
                                        && !t.eq_ignore_ascii_case("auto")
                                        && !t.eq_ignore_ascii_case("default"))
                                    .then_some(t)
                                });
                            let reported_model =
                                format_acp_reported_model(&agent.id, resolved_model_raw);

                            let (usage, usage_estimated) = match extract_reported_acp_usage(&outcome)
                            {
                                Some(reported) => (reported, false),
                                None => {
                                    let est_in = (audit.prompt_bytes / 4).max(1);
                                    let est_out = ((extracted.len() + reasoning_text.len()) as u64
                                        / 4)
                                    .max(1);
                                    let est_reasoning = (!reasoning_text.is_empty())
                                        .then_some((reasoning_text.len() as u64 / 4).max(1));
                                    (
                                        Usage {
                                            input_tokens: Some(est_in),
                                            cached_input_tokens: None,
                                            cache_write_input_tokens: None,
                                            cache_write_5m_input_tokens: None,
                                            cache_write_1h_input_tokens: None,
                                            cache_write_30m_input_tokens: None,
                                            cache_write_12h_input_tokens: None,
                                            output_tokens: Some(est_out),
                                            reasoning_tokens: est_reasoning,
                                            total_tokens: est_in.checked_add(est_out),
                                            actual_cost_microusd: None,
                                        },
                                        true,
                                    )
                                }
                            };

                            attempted_agents.push(json!({
                                "agent": agent.id,
                                "status": "completed",
                                "resolved_model": resolved_model_raw,
                            }));

                            receipt.stream_bytes_observed =
                                bytes_observed.max(raw_final.len() as u64);
                            receipt.stream_eof = true;
                            receipt.event_count = event_count;
                            receipt.response_completed = true;
                            receipt.reported_terminal_status =
                                Some(ReportedTerminalStatus::Completed);
                            receipt.reported_model = Some(reported_model.clone());
                            receipt.usage = usage.clone();
                            receipt.elapsed_ms =
                                started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                            receipt.stream_progress = Some(json!({
                                "profile": "provider-stream-progress-v1",
                                "wire": "acp_stdio",
                                "acp_agent": agent.id,
                                "acp_session_id": outcome.session_id,
                                "resolved_model": resolved_model_raw,
                                "response_completed": true,
                                "content_bytes": extracted.len(),
                                "reasoning_bytes": reasoning_text.len(),
                                "usage_estimated": usage_estimated,
                                "attempts": attempted_agents,
                            }));
                            receipt.private_output_items =
                                Some(RetainedOutputItems::capture_chat_completions(
                                    &extracted,
                                    (!reasoning_text.is_empty()).then_some(reasoning_text.as_str()),
                                ));

                            cancel_watcher.abort();
                            let disposition = if cancellation.is_cancelled() {
                                CompletionDisposition::Cancelled
                            } else {
                                CompletionDisposition::Ready
                            };

                            return Ok(ProviderOutput {
                                disposition,
                                response: extracted,
                                usage,
                                requested_model: settings.model.clone(),
                                reported_model: Some(reported_model),
                                requested_effort: settings.effort.clone(),
                                audit,
                                attempt: receipt,
                            });
                        }
                        Err(err) => {
                            receipt.stream_bytes_observed =
                                receipt.stream_bytes_observed.max(bytes_observed);
                            receipt.event_count = receipt.event_count.max(event_count);
                            let now_unix = acp_now_unix_ms() / 1000;
                            let meta = parse_acp_error_metadata(&err, now_unix);
                            let recorded = FabricRegistry::open_default().ok().and_then(|fabric| {
                                fabric
                                    .record_surface_outcome(
                                        &agent.id,
                                        None,
                                        SurfaceLaneKind::BrainAcp,
                                        Some(&err),
                                        meta.retry_after_secs,
                                        meta.http_status,
                                    )
                                    .ok()
                            });
                            if let Some(guard) = lease.take() {
                                let lease_detail =
                                    if extract_prompt_bytes_from_event_detail(&err).is_some() {
                                        err.clone()
                                    } else {
                                        format!("{err} (prompt_bytes={})", audit.prompt_bytes)
                                    };
                                guard.complete(
                                    meta.outcome_tag,
                                    meta.http_status,
                                    Some(&lease_detail),
                                );
                            }

                            match recorded {
                                Some(SurfaceOutcomeAction::AbuseBreakerTripped(cb)) => {
                                    if cb.requires_manual_reset {
                                        saw_manual_reset_breaker = true;
                                    } else {
                                        non_breaker_outcomes += 1;
                                        saw_retriable_throttle = true;
                                        update_earliest_unix(
                                            &mut runtime_earliest_retry,
                                            Some(cb.reset_at_unix),
                                        );
                                    }
                                }
                                Some(
                                    SurfaceOutcomeAction::RateLimited { reset_at_unix }
                                    | SurfaceOutcomeAction::Exhausted { reset_at_unix },
                                ) => {
                                    non_breaker_outcomes += 1;
                                    saw_retriable_throttle = true;
                                    update_earliest_unix(
                                        &mut runtime_earliest_retry,
                                        Some(reset_at_unix),
                                    );
                                }
                                _ => {
                                    if meta.is_abuse {
                                        saw_manual_reset_breaker = true;
                                    } else if meta.is_quota_or_rate_limit {
                                        non_breaker_outcomes += 1;
                                        saw_retriable_throttle = true;
                                        let fallback_ts = now_unix.saturating_add(
                                            meta.retry_after_secs.unwrap_or(180).max(5),
                                        );
                                        update_earliest_unix(
                                            &mut runtime_earliest_retry,
                                            Some(fallback_ts),
                                        );
                                    } else {
                                        non_breaker_outcomes += 1;
                                        saw_non_throttle_failure = true;
                                        saw_hard_non_output_failure = true;
                                    }
                                }
                            }

                            attempted_agents.push(json!({
                                "agent": agent.id,
                                "status": meta.outcome_tag,
                                "http_status": meta.http_status,
                                "retry_after_secs": meta.retry_after_secs,
                                "stream_bytes_observed": bytes_observed,
                                "reasoning_bytes": reasoning_text.len(),
                                "error": err,
                            }));
                            last_error = Some(err);
                        }
                    }
                }
            }

            cancel_watcher.abort();
            cancellation.clear_live_preview();

            let err_text =
                last_error.unwrap_or_else(|| "all installed ACP harnesses failed".to_owned());
            receipt.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;

            if cancellation.is_cancelled() || cancel_flag.load(Ordering::Relaxed) {
                receipt.reported_terminal_status = Some(ReportedTerminalStatus::Failed);
                receipt.stream_diagnostic =
                    Some(StreamDiagnostic::new("acp_prompt", None, "acp_cancelled"));
                receipt.stream_progress = Some(json!({
                    "profile": "provider-stream-progress-v1",
                    "wire": "acp_stdio",
                    "response_completed": false,
                    "error": err_text,
                    "attempts": attempted_agents,
                }));
                return Err(attempt_error(Failure::Cancelled, receipt));
            }

            if saw_manual_reset_breaker && non_breaker_outcomes == 0 {
                receipt.reported_terminal_status = Some(ReportedTerminalStatus::Failed);
                receipt.stream_diagnostic = Some(StreamDiagnostic::new(
                    "acp_safety",
                    None,
                    "acp_circuit_breaker_open",
                ));
                receipt.stream_progress = Some(json!({
                    "profile": "provider-stream-progress-v1",
                    "wire": "acp_stdio",
                    "response_completed": false,
                    "error": format!(
                        "ACP surface abuse/ToS circuit breaker tripped and requires manual operator reset: {err_text}"
                    ),
                    "attempts": attempted_agents,
                }));
                return Err(attempt_error(Failure::RemoteFailure, receipt));
            }

            if should_return_retriable_acp_throttle_for_turn(
                saw_retriable_throttle,
                saw_non_throttle_failure,
                saw_local_busy_fallback,
                saw_output_format_failure,
                saw_hard_non_output_failure,
                has_cooling_plan_peer,
            ) {
                let now_unix = acp_now_unix_ms() / 1000;
                let wait_secs = runtime_earliest_retry
                    .map(|ts| ts.saturating_sub(now_unix).max(1))
                    .unwrap_or(60)
                    .clamp(1, 86_400);
                receipt.http_status = Some(429);
                receipt.http_diagnostic = None;
                receipt.reported_terminal_status = None;
                receipt.rate_limit = Some(RateLimitDiagnostic {
                    retry_after_seconds: Some(wait_secs),
                    ..Default::default()
                });
                receipt.stream_diagnostic = Some(StreamDiagnostic::new(
                    "acp_safety",
                    None,
                    "acp_all_surfaces_cooling",
                ));
                let mut progress = json!({
                    "profile": "provider-stream-progress-v1",
                    "wire": "acp_stdio",
                    "response_completed": false,
                    "earliest_retry_unix": runtime_earliest_retry,
                    "retry_after_seconds": wait_secs,
                    "error": err_text,
                    "attempts": attempted_agents,
                });
                if !plan_exclusion_reasons.is_empty() {
                    if let Some(obj) = progress.as_object_mut() {
                        obj.insert("excluded".to_owned(), Value::Array(plan_exclusion_reasons));
                    }
                }
                receipt.stream_progress = Some(progress);
                return Err(attempt_error(Failure::HttpStatus, receipt));
            }

            if saw_output_format_failure && !saw_hard_non_output_failure {
                receipt.http_status = Some(503);
                receipt.http_diagnostic = None;
                receipt.reported_terminal_status = None;
                receipt.stream_diagnostic = Some(StreamDiagnostic::new(
                    "acp_prompt",
                    None,
                    "acp_non_json_or_empty_output",
                ));
                receipt.stream_progress = Some(json!({
                    "profile": "provider-stream-progress-v1",
                    "wire": "acp_stdio",
                    "response_completed": false,
                    "prompt_bytes": audit.prompt_bytes,
                    "error": err_text,
                    "attempts": attempted_agents,
                }));
                return Err(attempt_error(Failure::HttpStatus, receipt));
            }

            let (failure, rule) = classify_acp_failure(&err_text);
            if !matches!(failure, Failure::Timeout | Failure::Network) {
                receipt.reported_terminal_status = Some(ReportedTerminalStatus::Failed);
            }
            receipt.stream_diagnostic = Some(StreamDiagnostic::new("acp_prompt", None, rule));
            receipt.stream_progress = Some(json!({
                "profile": "provider-stream-progress-v1",
                "wire": "acp_stdio",
                "response_completed": false,
                "error": err_text,
                "attempts": attempted_agents,
            }));
            Err(attempt_error(failure, receipt))
        })
    }
}

fn should_skip_opencode_large_prompt_overflow(
    agent_id: &str,
    prompt_bytes: u64,
    candidates: &[AcpAgentDescriptor],
) -> bool {
    prompt_bytes >= ACP_BRAIN_OPENCODE_LARGE_PROMPT_BYTES as u64
        && is_opencode_agent(agent_id)
        && candidates.iter().any(|c| !is_opencode_agent(&c.id))
}

fn should_skip_degraded_overflow_candidate(
    tier: AcpCandidateRoutingTier,
    prompt_bytes: u64,
    saw_local_busy_healthy_peer: bool,
) -> bool {
    if !saw_local_busy_healthy_peer {
        return false;
    }
    tier.reliability_tier >= 2
        || (tier.reliability_tier >= 1
            && (tier.prompt_size_tier > 0 || is_large_acp_prompt(prompt_bytes)))
}

fn should_defer_acp_launch_spacing(
    pass: usize,
    current_tier: AcpCandidateRoutingTier,
    remaining_pass_tiers: &[AcpCandidateRoutingTier],
    wait_ms: u64,
) -> bool {
    if pass != 0 || remaining_pass_tiers.is_empty() {
        return false;
    }
    if remaining_pass_tiers
        .iter()
        .any(|peer| peer.sort_tuple() <= current_tier.sort_tuple())
    {
        return true;
    }
    wait_ms > ACP_BRAIN_MAX_SPACING_WAIT_MS
        && remaining_pass_tiers
            .iter()
            .any(|peer| peer.reliability_tier <= current_tier.reliability_tier)
}

fn should_return_retriable_acp_throttle(
    saw_retriable_throttle: bool,
    saw_non_throttle_failure: bool,
    saw_local_busy_fallback: bool,
) -> bool {
    saw_retriable_throttle && (!saw_non_throttle_failure || saw_local_busy_fallback)
}

fn should_return_retriable_acp_throttle_for_turn(
    saw_retriable_throttle: bool,
    saw_non_throttle_failure: bool,
    saw_local_busy_fallback: bool,
    saw_output_format_failure: bool,
    saw_hard_non_output_failure: bool,
    _has_cooling_plan_peer: bool,
) -> bool {
    if should_return_retriable_acp_throttle(
        saw_retriable_throttle,
        saw_non_throttle_failure,
        saw_local_busy_fallback,
    ) {
        return true;
    }
    saw_output_format_failure
        && !saw_hard_non_output_failure
        && (saw_retriable_throttle || saw_local_busy_fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ModelProvider, ProviderIntent};

    fn fake_desc(id: &str, transport: AcpTransport, installed: bool, custom: bool) -> AcpAgentDescriptor {
        AcpAgentDescriptor {
            id: id.to_owned(),
            display_name: id.to_owned(),
            transport,
            bin: id.to_owned(),
            args: Vec::new(),
            resolved_path: installed.then(|| PathBuf::from(format!("/usr/bin/{id}"))),
            installed,
            custom,
            env_passthrough: Vec::new(),
        }
    }

    #[test]
    fn extracts_json_from_clean_fenced_prose_and_nested_braces() {
        let clean = r#"{"version":5,"invocation":"inv-1","reply":"Hello"}"#;
        assert_eq!(extract_json_object_from_acp_text(clean, true), clean);

        let fenced = "```json\n{\"version\":5,\"invocation\":\"inv-2\",\"reply\":\"Fenced\"}\n```";
        assert_eq!(
            extract_json_object_from_acp_text(fenced, true),
            r#"{"version":5,"invocation":"inv-2","reply":"Fenced"}"#
        );

        let prose_and_nested = "Sure! Here is an example {not json} and your decision:\n\
            {\"version\":5,\"invocation\":\"inv-3\",\"reply\":\"Use {a: 1} and \\\"escaped {braces}\\\" safely\"}\n\
            Hope that helps!";
        assert_eq!(
            extract_json_object_from_acp_text(prose_and_nested, true),
            r#"{"version":5,"invocation":"inv-3","reply":"Use {a: 1} and \"escaped {braces}\" safely"}"#
        );

        let think_wrapped = "<think>Planning {internal: true}</think>\n```json\n\
            {\"version\":5,\"invocation\":\"inv-4\",\"reply\":\"After think\"}\n```";
        assert_eq!(
            extract_json_object_from_acp_text(think_wrapped, true),
            r#"{"version":5,"invocation":"inv-4","reply":"After think"}"#
        );

        let multiple_objs = "Example: {\"foo\":\"bar\"}\nFinal:\n{\"version\":5,\"invocation\":\"inv-5\",\"reply\":\"Real\"}";
        assert_eq!(
            extract_json_object_from_acp_text(multiple_objs, true),
            r#"{"version":5,"invocation":"inv-5","reply":"Real"}"#
        );

        let plain_prose = "  just plain text without json  ";
        assert_eq!(
            extract_json_object_from_acp_text(plain_prose, true),
            "just plain text without json"
        );
    }

    #[test]
    fn access_mode_acp_wire_profile_and_direct_settings_validate() {
        assert_eq!(AccessMode::Acp.destination(), "acp");
        assert!(!AccessMode::Acp.is_api_key());
        assert!(AccessMode::ALL.contains(&AccessMode::Acp));

        let profile = AccessMode::Acp.wire_profile();
        assert_eq!(profile.id, "acp_stdio_v1");
        assert_eq!(profile.url, "acp://stdio");
        assert_eq!(profile.authorization_header, "authorization");
        assert_eq!(profile.authorization_scheme, "");
        assert_eq!(profile.reusable_prefix_role, "system");
        assert_eq!(profile.input_role, "user");

        let settings = DirectSettings::acp("opencode", "auto");
        assert_eq!(settings.mode, AccessMode::Acp);
        assert_eq!(settings.acp_agent.as_deref(), Some("opencode"));
        assert_eq!(settings.model, "auto");
        assert_eq!(settings.effort, "default");
        settings.validate().expect("DirectSettings::acp must validate");

        let serialized = serde_json::to_value(&settings).unwrap();
        assert_eq!(serialized["mode"], "acp");
        assert_eq!(serialized["acp_agent"], "opencode");
        let roundtrip: DirectSettings = serde_json::from_value(serialized).unwrap();
        assert_eq!(roundtrip.acp_agent.as_deref(), Some("opencode"));
        roundtrip.validate().unwrap();

        let provider = settings
            .connect()
            .expect("ACP connect must not require API key")
            .with_working_directory(std::env::temp_dir());
        assert_eq!(provider.transport_profile(), Some("acp_stdio_v1"));
        let intent: ProviderIntent = provider.intent();
        assert_eq!(intent.model, "auto");
        assert_eq!(intent.effort, "default");

        let req = ProviderRequest {
            prompt: "SYSTEM_CONTRACT\n{\"invocation\":\"inv-acp-1\"}".to_owned(),
            reusable_prefix_bytes: Some("SYSTEM_CONTRACT\n".len()),
            stable_user_prefix_bytes: None,
            user_checkpoint_boundaries: Vec::new(),
            input_history: None,
            images: Vec::new(),
            output_schema: json_object_schema(),
            invocation_id: "inv-acp-1".to_owned(),
            max_output_tokens_cap: None,
            preferred_slot_id: None,
        };
        let call = provider.prepare(req).expect("ACP prepare must succeed");
        assert_eq!(call.audit().transport_profile, "acp_stdio_v1");
        assert_eq!(call.audit().invocation_id, "inv-acp-1");
        assert_eq!(
            call.audit().prompt_sha256,
            digest(b"SYSTEM_CONTRACT\n{\"invocation\":\"inv-acp-1\"}")
        );

        assert!(super::super::model_matches_requested(
            AccessMode::Acp,
            "auto",
            "acp/opencode:openai/gpt-5"
        ));
        assert!(super::super::model_matches_requested(
            AccessMode::Acp,
            "gemini-2.5-flash",
            "acp/gemini_cli:gemini-2.5-flash"
        ));
        assert!(!super::super::model_matches_requested(
            AccessMode::Acp,
            "gemini-2.5-flash",
            "unrelated-non-acp-model"
        ));
    }

    #[test]
    fn resolves_default_acp_brain_agent_in_deterministic_priority_order() {
        let agents = vec![
            fake_desc("codex", AcpTransport::CodexAppServer, true, false),
            fake_desc("claude", AcpTransport::ClaudeHeadless, true, false),
            fake_desc("gemini_cli", AcpTransport::StdioAcp, true, false),
            fake_desc("antigravity", AcpTransport::StdioAcp, true, false),
            fake_desc("opencode", AcpTransport::StdioAcp, true, false),
            fake_desc("goose", AcpTransport::StdioAcp, true, true),
        ];

        // Auto / None prefers opencode -> antigravity -> gemini_cli -> claude -> codex -> custom.
        assert_eq!(
            resolve_acp_brain_agent_from(&agents, None).map(|a| a.id),
            Some("opencode".to_owned())
        );
        assert_eq!(
            resolve_acp_brain_agent_from(&agents, Some("auto")).map(|a| a.id),
            Some("opencode".to_owned())
        );
        assert_eq!(
            resolve_acp_brain_agent_from(&agents, Some("agy")).map(|a| a.id),
            Some("antigravity".to_owned())
        );
        assert_eq!(
            resolve_acp_brain_agent_from(&agents, Some("gemini-cli")).map(|a| a.id),
            Some("gemini_cli".to_owned())
        );
        assert_eq!(
            resolve_acp_brain_agent_from(&agents, Some("goose")).map(|a| a.id),
            Some("goose".to_owned())
        );
        // Non-StdioAcp transports (ClaudeHeadless / CodexAppServer) are excluded.
        assert_eq!(resolve_acp_brain_agent_from(&agents, Some("claude")), None);
        assert_eq!(resolve_acp_brain_agent_from(&agents, Some("codex")), None);

        // Without opencode, antigravity comes next.
        let without_opencode: Vec<_> = agents
            .into_iter()
            .filter(|a| a.id != "opencode")
            .collect();
        assert_eq!(
            resolve_acp_brain_agent_from(&without_opencode, Some("auto")).map(|a| a.id),
            Some("antigravity".to_owned())
        );
    }

    #[test]
    fn acp_brain_candidates_strictly_exclude_cooling_disabled_and_breaker_surfaces() {
        use std::collections::HashSet;

        let agents = vec![
            fake_desc("gemini_cli", AcpTransport::StdioAcp, true, false),
            fake_desc("antigravity", AcpTransport::StdioAcp, true, false),
            fake_desc("opencode", AcpTransport::StdioAcp, true, false),
        ];

        // Healthy: preferred primary is placed first, followed by load-balanced healthy peers.
        let ordered = resolve_acp_brain_candidates_from(
            &agents,
            Some("opencode"),
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
        );
        let ids: Vec<&str> = ordered.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["opencode", "antigravity", "gemini_cli"]);

        // Cooling surface MUST be strictly excluded (NEVER re-appended to tail!).
        let cooling: HashSet<String> = ["opencode".to_owned()].into_iter().collect();
        let after_cd = resolve_acp_brain_candidates_from(
            &agents,
            Some("opencode"),
            &cooling,
            &HashSet::new(),
            &HashMap::new(),
        );
        let after_ids: Vec<&str> = after_cd.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(after_ids, vec!["antigravity", "gemini_cli"]);
        assert!(
            !after_ids.contains(&"opencode"),
            "cooling surface must never be re-appended for 429 hammering"
        );

        // Disabled surface is also strictly excluded.
        let disabled: HashSet<String> = ["antigravity".to_owned()].into_iter().collect();
        let after_dis = resolve_acp_brain_candidates_from(
            &agents,
            None,
            &cooling,
            &disabled,
            &HashMap::new(),
        );
        let dis_ids: Vec<&str> = after_dis.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(dis_ids, vec!["gemini_cli"]);

        // Breaker-open and velocity-capped surfaces are strictly excluded, and when ALL
        // matched surfaces require manual reset the plan flags `all_require_manual_reset`.
        let mut breaker_states: HashMap<String, AcpCandidateState> = HashMap::new();
        for id in ["opencode", "antigravity", "gemini_cli"] {
            breaker_states.insert(
                id.to_owned(),
                AcpCandidateState {
                    circuit_open: true,
                    circuit_requires_manual_reset: true,
                    circuit_reason: Some("captcha challenge".to_owned()),
                    routable: false,
                    ..Default::default()
                },
            );
        }
        let breaker_plan = plan_acp_brain_candidates_from(&agents, None, false, 0, &breaker_states);
        assert!(breaker_plan.eligible.is_empty());
        assert!(breaker_plan.all_require_manual_reset);

        // When all surfaces are cooling/velocity-capped, earliest_retry_unix is computed.
        let mut cooling_states: HashMap<String, AcpCandidateState> = HashMap::new();
        cooling_states.insert(
            "opencode".to_owned(),
            AcpCandidateState {
                routable: false,
                earliest_retry_unix: Some(1_800_000_200),
                ..Default::default()
            },
        );
        cooling_states.insert(
            "antigravity".to_owned(),
            AcpCandidateState {
                velocity_capped: true,
                earliest_retry_unix: Some(1_800_000_090),
                ..Default::default()
            },
        );
        cooling_states.insert(
            "gemini_cli".to_owned(),
            AcpCandidateState {
                routable: false,
                earliest_retry_unix: Some(1_800_000_300),
                ..Default::default()
            },
        );
        let cool_plan = plan_acp_brain_candidates_from(&agents, None, false, 0, &cooling_states);
        assert!(cool_plan.eligible.is_empty());
        assert!(!cool_plan.all_require_manual_reset);
        assert_eq!(cool_plan.earliest_retry_unix, Some(1_800_000_090));

        // First-progress timeout scales up for large prompts and caps at 150s.
        assert_eq!(scaled_first_progress_timeout(20_000), Duration::from_secs(75));
        assert_eq!(scaled_first_progress_timeout(180_000), Duration::from_secs(102));
        assert_eq!(scaled_first_progress_timeout(1_000_000), Duration::from_secs(150));
    }

    #[test]
    fn acp_brain_spreads_load_by_utilization_headroom_and_launch_recency() {
        use std::collections::HashSet;

        let agents = vec![
            fake_desc("gemini_cli", AcpTransport::StdioAcp, true, false),
            fake_desc("antigravity", AcpTransport::StdioAcp, true, false),
            fake_desc("opencode", AcpTransport::StdioAcp, true, false),
        ];

        // Turn 1 active on opencode (1/2) -> Turn 2 spreads to antigravity (0/2) first.
        let mut inflight: HashMap<String, (u32, u32)> = HashMap::new();
        inflight.insert("opencode".to_owned(), (1, 2));
        inflight.insert("antigravity".to_owned(), (0, 2));
        inflight.insert("gemini_cli".to_owned(), (0, 2));
        let turn2 = resolve_acp_brain_candidates_from(
            &agents,
            None,
            &HashSet::new(),
            &HashSet::new(),
            &inflight,
        );
        assert_eq!(
            turn2.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["antigravity", "gemini_cli", "opencode"]
        );

        // Turn 1 & 2 active on opencode & antigravity -> Turn 3 spreads to gemini_cli (0/2) first.
        inflight.insert("antigravity".to_owned(), (1, 2));
        let turn3 = resolve_acp_brain_candidates_from(
            &agents,
            None,
            &HashSet::new(),
            &HashSet::new(),
            &inflight,
        );
        assert_eq!(
            turn3.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["gemini_cli", "opencode", "antigravity"]
        );

        // Pinned preferred surface at full concurrency cap (2/2) spills to free healthy peers first.
        inflight.insert("opencode".to_owned(), (2, 2));
        inflight.insert("antigravity".to_owned(), (0, 2));
        inflight.insert("gemini_cli".to_owned(), (1, 2));
        let pinned_full = resolve_acp_brain_candidates_from(
            &agents,
            Some("opencode"),
            &HashSet::new(),
            &HashSet::new(),
            &inflight,
        );
        assert_eq!(
            pinned_full.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["antigravity", "gemini_cli", "opencode"]
        );

        // Tied at 0/2 inflight: higher headroom wins, then least-recently-launched wins.
        let mut states: HashMap<String, AcpCandidateState> = HashMap::new();
        states.insert(
            "opencode".to_owned(),
            AcpCandidateState {
                headroom: 0.5,
                last_launch_unix_ms: 1_000,
                ..Default::default()
            },
        );
        states.insert(
            "antigravity".to_owned(),
            AcpCandidateState {
                headroom: 1.0,
                last_launch_unix_ms: 5_000,
                ..Default::default()
            },
        );
        states.insert(
            "gemini_cli".to_owned(),
            AcpCandidateState {
                headroom: 1.0,
                last_launch_unix_ms: 2_000,
                ..Default::default()
            },
        );
        let spread = plan_acp_brain_candidates_from(&agents, None, false, 0, &states);
        assert_eq!(
            spread
                .eligible
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["gemini_cli", "antigravity", "opencode"]
        );
    }

    #[test]
    fn resolve_acp_candidate_model_never_forwards_literal_default_and_honors_fabric_pref() {
        assert_eq!(
            resolve_acp_candidate_model("default", "opencode", 0, None),
            None
        );
        assert_eq!(
            resolve_acp_candidate_model("DEFAULT", "opencode", 0, Some("openai/gpt-5")),
            Some("openai/gpt-5".to_owned())
        );
        assert_eq!(
            resolve_acp_candidate_model("auto", "antigravity", 0, Some("gemini-2.5-pro")),
            Some("gemini-2.5-pro".to_owned())
        );
        assert_eq!(
            resolve_acp_candidate_model("", "gemini_cli", 0, Some("default")),
            None
        );
        assert_eq!(
            resolve_acp_candidate_model("acp/opencode:default", "opencode", 0, None),
            None
        );
        assert_eq!(
            resolve_acp_candidate_model(
                "acp/opencode:default",
                "opencode",
                0,
                Some("openai/gpt-5")
            ),
            Some("openai/gpt-5".to_owned())
        );
        assert_eq!(
            resolve_acp_candidate_model("acp/opencode:openai/gpt-5", "opencode", 0, None),
            Some("openai/gpt-5".to_owned())
        );
        // Fallback harness (attempt_idx > 0) uses its own fabric preference, not primary model.
        assert_eq!(
            resolve_acp_candidate_model(
                "openai/gpt-5",
                "gemini_cli",
                1,
                Some("gemini-2.5-flash")
            ),
            Some("gemini-2.5-flash".to_owned())
        );
    }

    #[test]
    fn acp_error_metadata_extracts_retry_after_ms_delay_resets_and_abuse_signals() {
        let now = 1_766_670_000u64;

        let opencode_err = r#"ACP RPC error (id=8): {"data":{"errorName":"provider.free-limit","status":429,"retryAfterMs":4500}}"#;
        let oc = parse_acp_error_metadata(opencode_err, now);
        assert_eq!(oc.http_status, Some(429));
        assert_eq!(oc.retry_after_secs, Some(5));
        assert!(oc.is_quota_or_rate_limit);
        assert!(!oc.is_abuse);
        assert_eq!(oc.outcome_tag, "rate_limited");

        let gemini_err = r#"ACP RPC error: {"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"retryDelay":"12.5s"}]}}"#;
        let gem = parse_acp_error_metadata(gemini_err, now);
        assert_eq!(gem.http_status, Some(429));
        assert_eq!(gem.retry_after_secs, Some(13));
        assert!(gem.is_quota_or_rate_limit);
        assert_eq!(gem.outcome_tag, "rate_limited");

        let reset_err = "ACP upstream rate limited (resets_at=1766670600)";
        let rst = parse_acp_error_metadata(reset_err, now);
        assert_eq!(rst.http_status, Some(429));
        assert_eq!(rst.retry_after_secs, Some(600));
        assert_eq!(rst.outcome_tag, "rate_limited");

        let abuse_err = "HTTP 403 Forbidden: Unusual traffic detected. Please verify your identity via CAPTCHA.";
        let ab = parse_acp_error_metadata(abuse_err, now);
        assert_eq!(ab.http_status, Some(403));
        assert!(ab.is_abuse);
        assert_eq!(ab.outcome_tag, "abuse_breaker");
        assert_eq!(
            classify_acp_failure(abuse_err),
            (Failure::RemoteFailure, "acp_abuse_or_tos_breaker")
        );
    }

    #[test]
    fn non_json_failure_with_busy_healthy_fallback_retries_instead_of_pausing() {
        // Primary harness returned non-JSON, healthy fallback was at 2/2 concurrency_full:
        // must return retriable throttle (429 backoff) rather than permanent RemoteFailure.
        assert!(should_return_retriable_acp_throttle(true, true, true));
        // All harnesses returned throttle / cooldown with no hard failures: retriable.
        assert!(should_return_retriable_acp_throttle(true, false, false));
        // Primary failed non-JSON and fallback was NOT locally busy (no free fallback left):
        assert!(!should_return_retriable_acp_throttle(true, true, false));
        // Pure non-throttle failure with zero throttled fallbacks: permanent RemoteFailure.
        assert!(!should_return_retriable_acp_throttle(false, true, false));
    }

    #[test]
    fn acp_brain_prompt_size_and_reliability_ranking_prefers_strong_harnesses_on_large_prompts() {
        assert!(!is_large_acp_prompt(0));
        assert!(!is_large_acp_prompt(ACP_BRAIN_LARGE_PROMPT_BYTES - 1));
        assert!(is_large_acp_prompt(ACP_BRAIN_LARGE_PROMPT_BYTES));
        assert_eq!(acp_prompt_size_tier("opencode", 63_999), 0);
        assert_eq!(acp_prompt_size_tier("opencode", 64_000), 1);
        assert_eq!(acp_prompt_size_tier("antigravity", 180_000), 0);
        assert_eq!(acp_prompt_size_tier("claude", 180_000), 0);
        assert_eq!(acp_prompt_size_tier("codex", 180_000), 0);
        assert_eq!(acp_prompt_size_tier("gemini_cli", 180_000), 0);

        let agents = vec![
            fake_desc("codex", AcpTransport::StdioAcp, true, false),
            fake_desc("claude", AcpTransport::StdioAcp, true, false),
            fake_desc("gemini_cli", AcpTransport::StdioAcp, true, false),
            fake_desc("antigravity", AcpTransport::StdioAcp, true, false),
            fake_desc("opencode", AcpTransport::StdioAcp, true, false),
        ];

        // Small prompt (< 64 KB): keeps deterministic default order with opencode first.
        let small_plan = plan_acp_brain_candidates_from(&agents, None, false, 12_000, &HashMap::new());
        assert_eq!(
            small_plan
                .eligible
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode", "antigravity", "gemini_cli", "claude", "codex"]
        );
        assert_eq!(small_plan.candidate_tiers["opencode"].sort_tuple(), (0, 0));

        // Large prompt (>= 64 KB), all idle: strong harnesses ahead of opencode in large-prompt order.
        let large_idle = plan_acp_brain_candidates_from(&agents, None, false, 180_000, &HashMap::new());
        assert_eq!(
            large_idle
                .eligible
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["antigravity", "claude", "codex", "gemini_cli", "opencode"]
        );
        assert_eq!(large_idle.candidate_tiers["antigravity"].sort_tuple(), (0, 0));
        assert_eq!(large_idle.candidate_tiers["opencode"].sort_tuple(), (0, 1));

        // Large prompt with strong harnesses at 1/2 (still has free slot) vs idle opencode 0/2:
        // prompt_size_tier beats utilization, so antigravity/claude/codex/gemini_cli stay ahead.
        let mut busy_half: HashMap<String, AcpCandidateState> = HashMap::new();
        for id in ["antigravity", "claude", "codex", "gemini_cli"] {
            busy_half.insert(
                id.to_owned(),
                AcpCandidateState {
                    active_inflight: 1,
                    max_concurrent_inflight: 2,
                    ..Default::default()
                },
            );
        }
        busy_half.insert(
            "opencode".to_owned(),
            AcpCandidateState {
                active_inflight: 0,
                max_concurrent_inflight: 2,
                ..Default::default()
            },
        );
        let large_half = plan_acp_brain_candidates_from(&agents, None, false, 180_000, &busy_half);
        assert_eq!(
            large_half
                .eligible
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["antigravity", "claude", "codex", "gemini_cli", "opencode"]
        );

        // Large prompt with all strong harnesses full (2/2) vs reliable idle opencode (0/2):
        // has_free_slot beats prompt_size_tier so reliable opencode serves as overflow.
        let mut paid_full = busy_half.clone();
        for id in ["antigravity", "claude", "codex", "gemini_cli"] {
            paid_full.get_mut(id).unwrap().active_inflight = 2;
        }
        let large_overflow =
            plan_acp_brain_candidates_from(&agents, None, false, 180_000, &paid_full);
        assert_eq!(
            large_overflow
                .eligible
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode", "antigravity", "claude", "codex", "gemini_cli"]
        );

        // Same 2/2 full strong harnesses, but opencode is reliability-degraded (tier 1):
        // reliability_tier beats has_free_slot so degraded opencode drops behind reliable harnesses.
        let mut degraded_overflow_states = paid_full;
        degraded_overflow_states
            .get_mut("opencode")
            .unwrap()
            .output_reliability = AcpOutputReliability {
            recent_samples: 2,
            recent_output_failures: 2,
            consecutive_output_failures: 2,
        };
        let large_degraded = plan_acp_brain_candidates_from(
            &agents,
            None,
            false,
            180_000,
            &degraded_overflow_states,
        );
        assert_eq!(
            large_degraded
                .eligible
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["antigravity", "claude", "codex", "gemini_cli", "opencode"]
        );
        assert_eq!(large_degraded.candidate_tiers["opencode"].sort_tuple(), (1, 1));

        // Pinned preferred harness hoists when reliable, but does NOT hoist when degraded
        // (unless no_fallback=true).
        let mut pinned_states: HashMap<String, AcpCandidateState> = HashMap::new();
        pinned_states.insert(
            "opencode".to_owned(),
            AcpCandidateState {
                output_reliability: AcpOutputReliability {
                    recent_samples: 2,
                    recent_output_failures: 2,
                    consecutive_output_failures: 2,
                },
                ..Default::default()
            },
        );
        let pinned_healthy =
            plan_acp_brain_candidates_from(&agents, Some("opencode"), false, 180_000, &HashMap::new());
        assert_eq!(pinned_healthy.eligible[0].id, "opencode");

        let pinned_degraded =
            plan_acp_brain_candidates_from(&agents, Some("opencode"), false, 180_000, &pinned_states);
        assert_eq!(pinned_degraded.eligible[0].id, "antigravity");
        assert_eq!(pinned_degraded.eligible.last().unwrap().id, "opencode");

        let pinned_strict =
            plan_acp_brain_candidates_from(&agents, Some("opencode"), true, 180_000, &pinned_states);
        assert_eq!(
            pinned_strict
                .eligible
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode"]
        );
    }

    #[test]
    fn acp_output_reliability_buckets_by_prompt_size_and_queries_surface_slug_in_sqlite() {
        assert_eq!(
            extract_prompt_bytes_from_event_detail("brain:inv-42:prompt_bytes=180000"),
            Some(180_000)
        );
        assert_eq!(
            extract_prompt_bytes_from_event_detail(
                "ACP agent `opencode` returned non-JSON text (prompt_bytes=92000)"
            ),
            Some(92_000)
        );
        assert_eq!(
            extract_prompt_bytes_from_event_detail(
                "ACP agent `opencode` exited with empty final text (reasoning-only or empty response; prompt_bytes=12345)"
            ),
            Some(12_345)
        );
        assert_eq!(extract_prompt_bytes_from_event_detail("brain:legacy-only"), None);
        assert_eq!(
            extract_prompt_bytes_from_event_detail("other_prompt_bytes=99999"),
            None
        );

        // Pure prompt-size bucketing: small successes must NOT clear a large-prompt failure streak,
        // and large failures must NOT demote small prompts.
        let mixed = [
            ("non_json_output", Some("ACP agent `opencode` returned non-JSON text (prompt_bytes=180000)")),
            ("succeeded", Some("brain:inv-small-1:prompt_bytes=12000")),
            ("empty_final_text", Some("ACP agent `opencode` exited with empty final text (prompt_bytes=95000)")),
            ("succeeded", Some("brain:inv-large-1:prompt_bytes=110000")),
        ];
        let large_rel = summarize_acp_output_reliability(mixed, 150_000);
        assert_eq!(large_rel.recent_samples, 3);
        assert_eq!(large_rel.recent_output_failures, 2);
        assert_eq!(large_rel.consecutive_output_failures, 2);
        assert_eq!(large_rel.penalty_tier(), 1);
        assert!(large_rel.is_degraded());

        let small_rel = summarize_acp_output_reliability(mixed, 12_000);
        assert_eq!(small_rel.recent_samples, 1);
        assert_eq!(small_rel.recent_output_failures, 0);
        assert_eq!(small_rel.consecutive_output_failures, 0);
        assert_eq!(small_rel.penalty_tier(), 0);
        assert!(!small_rel.is_degraded());

        // Untagged legacy rows apply to BOTH buckets.
        let legacy = [
            ("non_json_output", Some("legacy non-json failure without tag")),
            ("empty_final_text", None),
        ];
        assert_eq!(summarize_acp_output_reliability(legacy, 180_000).penalty_tier(), 1);
        assert_eq!(summarize_acp_output_reliability(legacy, 8_000).penalty_tier(), 1);

        // Ratio & severe tier thresholds (3/4 = 0.75 severe even with broken streak).
        let severe_ratio = [
            ("succeeded", Some("brain:inv-ok:prompt_bytes=100000")),
            ("non_json_output", Some("prompt_bytes=100000")),
            ("non_json_output", Some("prompt_bytes=100000")),
            ("empty_final_text", Some("prompt_bytes=100000")),
        ];
        let sev = summarize_acp_output_reliability(severe_ratio, 100_000);
        assert_eq!(sev.consecutive_output_failures, 0);
        assert_eq!(sev.penalty_tier(), 2);

        // Real SQLite query check via FabricRegistry::open, including surface_slug mapping
        // for `claude` -> `claude_subscription` and `codex` -> `codex_acp`.
        let tmp = tempfile::tempdir().expect("tempdir for fabric sqlite reliability test");
        let db_path = tmp.path().join("fabric.sqlite");
        let fabric = FabricRegistry::open(&db_path).expect("open test fabric registry");
        let now_ms = acp_now_unix_ms().max(ACP_BRAIN_RELIABILITY_WINDOW_MS + 60_000);

        let insert_event = |surface: &str,
                            lane_kind: &str,
                            outcome: &str,
                            launched_ms: u64,
                            detail: Option<&str>| {
            fabric
                .db
                .execute(
                    "INSERT INTO surface_usage_events(
                         surface, pool_id, lane_kind, outcome, launched_unix_ms, completed_unix_ms, http_status, detail
                     ) VALUES(?1, NULL, ?2, ?3, ?4, ?4, 200, ?5)",
                    rusqlite::params![
                        surface,
                        lane_kind,
                        outcome,
                        i64::try_from(launched_ms).unwrap(),
                        detail,
                    ],
                )
                .expect("insert test surface_usage_event");
        };

        // OpenCode: 2 recent large failures + 1 recent small success + 1 stale (>30m) large failure
        // + 1 workcell_acp failure + 1 rate_limited row (last three must be ignored by SQL).
        insert_event(
            "opencode",
            SurfaceLaneKind::BrainAcp.as_str(),
            "non_json_output",
            now_ms - 120_000,
            Some("ACP agent `opencode` returned non-JSON text (prompt_bytes=180000)"),
        );
        insert_event(
            "opencode",
            SurfaceLaneKind::BrainAcp.as_str(),
            "empty_final_text",
            now_ms - 60_000,
            Some("ACP agent `opencode` exited with empty final text (prompt_bytes=90000)"),
        );
        insert_event(
            "opencode",
            SurfaceLaneKind::BrainAcp.as_str(),
            "succeeded",
            now_ms - 30_000,
            Some("brain:inv-small:prompt_bytes=8000"),
        );
        insert_event(
            "opencode",
            SurfaceLaneKind::BrainAcp.as_str(),
            "non_json_output",
            now_ms - ACP_BRAIN_RELIABILITY_WINDOW_MS - 1_000,
            Some("stale prompt_bytes=180000"),
        );
        insert_event(
            "opencode",
            SurfaceLaneKind::WorkcellAcp.as_str(),
            "non_json_output",
            now_ms - 10_000,
            Some("workcell prompt_bytes=180000"),
        );
        insert_event(
            "opencode",
            SurfaceLaneKind::BrainAcp.as_str(),
            "rate_limited",
            now_ms - 5_000,
            Some("429 prompt_bytes=180000"),
        );

        let oc_large = recent_acp_output_reliability(&fabric, "opencode", now_ms, 180_000);
        assert_eq!(oc_large.recent_samples, 2);
        assert_eq!(oc_large.recent_output_failures, 2);
        assert_eq!(oc_large.consecutive_output_failures, 2);
        assert_eq!(oc_large.penalty_tier(), 1);

        let oc_small = recent_acp_output_reliability(&fabric, "opencode", now_ms, 8_000);
        assert_eq!(oc_small.recent_samples, 1);
        assert_eq!(oc_small.recent_output_failures, 0);
        assert_eq!(oc_small.penalty_tier(), 0);

        // `claude` stores usage events under `claude_subscription`, `codex` under `codex_acp`.
        for i in 0..4u64 {
            insert_event(
                PoolSurfaceKind::ClaudeSubscription.surface_slug(),
                SurfaceLaneKind::BrainAcp.as_str(),
                "non_json_output",
                now_ms - (40_000 - i * 5_000),
                Some("ACP agent `claude` returned non-JSON text (prompt_bytes=120000)"),
            );
        }
        for i in 0..2u64 {
            insert_event(
                PoolSurfaceKind::CodexAcp.surface_slug(),
                SurfaceLaneKind::BrainAcp.as_str(),
                "empty_final_text",
                now_ms - (20_000 - i * 5_000),
                Some("ACP agent `codex` exited with empty final text (prompt_bytes=120000)"),
            );
        }

        let claude_state = candidate_state_from_fabric(
            &fabric,
            &fake_desc("claude", AcpTransport::StdioAcp, true, false),
            now_ms,
            120_000,
        );
        assert_eq!(claude_state.output_reliability.recent_samples, 4);
        assert_eq!(claude_state.output_reliability.consecutive_output_failures, 4);
        assert_eq!(claude_state.output_reliability.penalty_tier(), 2);

        let codex_state = candidate_state_from_fabric(
            &fabric,
            &fake_desc("codex", AcpTransport::StdioAcp, true, false),
            now_ms,
            120_000,
        );
        assert_eq!(codex_state.output_reliability.recent_samples, 2);
        assert_eq!(codex_state.output_reliability.penalty_tier(), 1);

        // Verify lease acquire + complete("succeeded", Some(200), None) preserves prompt_bytes
        // in `detail` via COALESCE(?5, detail).
        let guard = fabric
            .try_acquire_surface_lease(
                PoolSurfaceKind::Antigravity,
                SurfaceLaneKind::BrainAcp,
                "brain:inv-ok:prompt_bytes=140000",
                ACP_BRAIN_LEASE_TTL_SECS,
            )
            .expect("acquire test antigravity lease");
        guard.complete("succeeded", Some(200), None);
        let agy_now = acp_now_unix_ms().saturating_add(1_000);
        let agy_large = recent_acp_output_reliability(&fabric, "antigravity", agy_now, 140_000);
        assert_eq!(agy_large.recent_samples, 1);
        assert_eq!(agy_large.recent_output_failures, 0);
        let agy_small = recent_acp_output_reliability(&fabric, "antigravity", agy_now, 4_000);
        assert_eq!(agy_small.recent_samples, 0);
    }

    #[test]
    fn acp_launch_spacing_and_degraded_overflow_guards_protect_large_prompt_tiers() {
        let degraded = AcpOutputReliability {
            recent_samples: 2,
            recent_output_failures: 2,
            consecutive_output_failures: 2,
        };
        let severe = AcpOutputReliability {
            recent_samples: 4,
            recent_output_failures: 4,
            consecutive_output_failures: 4,
        };

        let agy_strong =
            AcpCandidateRoutingTier::for_candidate("antigravity", 180_000, AcpOutputReliability::default());
        let claude_strong =
            AcpCandidateRoutingTier::for_candidate("claude", 180_000, AcpOutputReliability::default());
        let oc_reliable_large =
            AcpCandidateRoutingTier::for_candidate("opencode", 180_000, AcpOutputReliability::default());
        let oc_degraded_large =
            AcpCandidateRoutingTier::for_candidate("opencode", 180_000, degraded);
        let paid_degraded_small =
            AcpCandidateRoutingTier::for_candidate("gemini_cli", 10_000, degraded);
        let paid_severe_small =
            AcpCandidateRoutingTier::for_candidate("gemini_cli", 10_000, severe);

        // <= 5s spacing wait on antigravity (0,0) waits briefly rather than downgrading
        // to opencode (0,1) or a degraded harness (1,1).
        assert!(!should_defer_acp_launch_spacing(0, agy_strong, &[oc_reliable_large], 2_000));
        assert!(!should_defer_acp_launch_spacing(0, agy_strong, &[oc_reliable_large], 5_000));
        assert!(!should_defer_acp_launch_spacing(0, agy_strong, &[oc_degraded_large], 2_000));
        assert!(!should_defer_acp_launch_spacing(0, agy_strong, &[oc_degraded_large], 8_000));

        // > 5s wait may defer to reliable opencode (0,1), and ANY pass-0 wait still defers to
        // an equal-or-better peer (0,0) harness; pass 1 never defers.
        assert!(should_defer_acp_launch_spacing(0, agy_strong, &[oc_reliable_large], 6_000));
        assert!(should_defer_acp_launch_spacing(
            0,
            agy_strong,
            &[claude_strong, oc_reliable_large],
            2_000
        ));
        assert!(!should_defer_acp_launch_spacing(1, agy_strong, &[claude_strong], 2_000));
        assert!(!should_defer_acp_launch_spacing(0, agy_strong, &[], 2_000));

        // Degraded overflow guard: skips degraded candidates when a healthy peer was merely
        // ConcurrencyFull, while keeping reliable opencode eligible and allowing last-resort
        // attempts when no healthy peer was locally busy.
        assert!(!should_skip_degraded_overflow_candidate(agy_strong, 180_000, true));
        assert!(!should_skip_degraded_overflow_candidate(oc_reliable_large, 180_000, true));
        assert!(should_skip_degraded_overflow_candidate(oc_degraded_large, 180_000, true));
        assert!(!should_skip_degraded_overflow_candidate(oc_degraded_large, 180_000, false));
        assert!(should_skip_degraded_overflow_candidate(paid_degraded_small, 180_000, true));
        assert!(should_skip_degraded_overflow_candidate(paid_severe_small, 10_000, true));
        assert!(!should_skip_degraded_overflow_candidate(paid_severe_small, 10_000, false));
        assert!(!should_skip_degraded_overflow_candidate(paid_degraded_small, 10_000, true));
    }

    #[test]
    fn acp_output_format_failure_retries_cleanly_with_cooling_or_busy_peers() {
        // Output-format failure on a healthy candidate while another excluded peer was cooling in
        // the initial plan MUST NOT hijack into a multi-hour 429 (`acp_all_surfaces_cooling`);
        // route directly to synthetic HTTP 503 fast-retry instead.
        assert!(!should_return_retriable_acp_throttle_for_turn(
            false, true, false, true, false, true
        ));
        // Output-format failure while another peer hit runtime rate-limit/cooldown -> 429 retry.
        assert!(should_return_retriable_acp_throttle_for_turn(
            true, true, false, true, false, false
        ));
        // Output-format failure while another peer hit ConcurrencyFull -> 429 retry.
        assert!(should_return_retriable_acp_throttle_for_turn(
            true, true, true, true, false, false
        ));
        // Pure output-format failure with NO cooling/busy peers -> false here so dispatch_guarded
        // returns synthetic retriable HTTP 503 (`acp_non_json_or_empty_output`) instead of 429.
        assert!(!should_return_retriable_acp_throttle_for_turn(
            false, true, false, true, false, false
        ));
        // Hard non-output failure with only a cooling peer (no local busy fallback) does NOT
        // mask into 429.
        assert!(!should_return_retriable_acp_throttle_for_turn(
            false, true, false, true, true, true
        ));
        assert!(!should_return_retriable_acp_throttle_for_turn(
            true, true, false, false, true, false
        ));
        // Hard non-output failure WITH local busy fallback still retries (429).
        assert!(should_return_retriable_acp_throttle_for_turn(
            true, true, true, false, true, false
        ));
        // Pure throttle with no failures -> 429 retry.
        assert!(should_return_retriable_acp_throttle_for_turn(
            true, false, false, false, false, false
        ));

        // Failure classification handles non-json output cleanly alongside empty/timeout/spawn.
        assert_eq!(
            classify_acp_failure("ACP agent `opencode` returned non-JSON text (prompt_bytes=180000)"),
            (Failure::Protocol, "acp_non_json_output")
        );
        assert_eq!(
            classify_acp_failure(
                "ACP agent `opencode` exited with empty final text (reasoning-only or empty response; prompt_bytes=180000)"
            ),
            (Failure::Protocol, "acp_empty_or_eof")
        );
        assert_eq!(
            classify_acp_failure("ACP prompt timed out after 300s"),
            (Failure::Timeout, "acp_timeout_or_stall")
        );
        assert_eq!(
            classify_acp_failure("failed to spawn opencode"),
            (Failure::Network, "acp_spawn_failed")
        );
    }

    #[test]
    fn classifies_local_acp_pacing_backoffs_fail_closed() {
        let make_progress = |attempts: Value| {
            json!({
                "profile": "provider-stream-progress-v1",
                "wire": "acp_stdio",
                "response_completed": false,
                "attempts": attempts,
            })
        };

        // Pure local concurrency pacing + degraded overflow skip -> SuppressFriction.
        let degraded_overflow = make_progress(json!([
            { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "claude", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "opencode", "status": "skipped_degraded_overflow" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&degraded_overflow)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );
        assert!(is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&degraded_overflow)
        ));

        // non_json_output + healthy peers busy -> SuppressFriction.
        let non_json_busy = make_progress(json!([
            { "agent": "opencode", "status": "non_json_output" },
            { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "claude", "status": "concurrency_full", "active": 2, "max": 2 }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&non_json_busy)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );
        assert!(is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&non_json_busy)
        ));

        // empty_final_text + healthy peers busy -> SuppressFriction.
        let empty_busy = make_progress(json!([
            { "agent": "opencode", "status": "empty_final_text" },
            { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "gemini_cli", "status": "concurrency_full", "active": 2, "max": 2 }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&empty_busy)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );
        assert!(is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&empty_busy)
        ));

        // concurrency_full + skipped_large_prompt_overflow -> SuppressFriction.
        let large_overflow_skip = make_progress(json!([
            { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "opencode", "status": "skipped_large_prompt_overflow", "prompt_bytes": 180_000 }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&large_overflow_skip)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );
        assert!(is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&large_overflow_skip)
        ));

        // lease_denied with explicit local pacing reasons -> SuppressFriction.
        let lease_pacing = make_progress(json!([
            { "agent": "antigravity", "status": "lease_denied", "detail": "surface 'antigravity' concurrency full (2/2)" },
            { "agent": "claude", "status": "lease_denied", "detail": "surface 'claude_subscription' launch spacing active (1500ms remaining)" },
            { "agent": "gemini_cli", "status": "lease_denied", "detail": "velocity budget exhausted" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&lease_pacing)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );
        assert!(is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&lease_pacing)
        ));

        // lease_denied with cooldown / circuit breaker / quota / exhausted / disabled / unknown -> fail-closed NotLocalPacing.
        for bad_detail in [
            "in cooldown for 180s",
            "surface 'antigravity' in cooldown until 1800000000: rate limited",
            "circuit breaker open",
            "surface 'opencode' circuit breaker is open until 1800000000",
            "upstream quota exhausted",
            "resource exhausted",
            "velocity budget quota exceeded",
            "surface 'gemini_cli' is explicitly disabled",
            "surface lease registry error: sqlite busy",
            "unrecognized denial reason",
            "",
        ] {
            let denied = make_progress(json!([
                { "agent": "antigravity", "status": "lease_denied", "detail": bad_detail }
            ]));
            assert_eq!(
                classify_local_acp_pacing_backoff(Some(429), Some(&denied)),
                SyntheticAcp429BackoffDisposition::NotLocalPacing,
                "lease_denied with detail `{bad_detail}` must fail closed"
            );
            assert!(!is_local_acp_concurrency_pacing_backoff(
                Some(429),
                Some(&denied)
            ));
        }

        // concurrency_full + timeout/failed -> NonQuotaBusyFallback { has_transport_failure: true }.
        let busy_timeout = make_progress(json!([
            { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "opencode", "status": "timeout", "http_status": null }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&busy_timeout)),
            SyntheticAcp429BackoffDisposition::NonQuotaBusyFallback {
                has_transport_failure: true
            }
        );
        assert!(is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&busy_timeout)
        ));

        // concurrency_full + unauthenticated/cancelled -> NonQuotaBusyFallback { has_transport_failure: false }.
        let busy_unauth = make_progress(json!([
            { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "claude", "status": "unauthenticated", "http_status": 401 }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&busy_unauth)),
            SyntheticAcp429BackoffDisposition::NonQuotaBusyFallback {
                has_transport_failure: false
            }
        );
        assert!(is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&busy_unauth)
        ));

        // concurrency_full + real upstream rate_limited (429) or payment/quota (402) -> NotLocalPacing.
        let busy_with_real_429 = make_progress(json!([
            { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "gemini_cli", "status": "rate_limited", "http_status": 429 }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&busy_with_real_429)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );
        assert!(!is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&busy_with_real_429)
        ));

        let busy_with_402 = make_progress(json!([
            { "agent": "antigravity", "status": "concurrency_full", "active": 2, "max": 2 },
            { "agent": "claude", "status": "failed", "http_status": 402 }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&busy_with_402)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );

        // non_json_output alone (no local pacing attempt) -> NotLocalPacing.
        let non_json_only = make_progress(json!([
            { "agent": "opencode", "status": "non_json_output" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&non_json_only)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );
        assert!(!is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&non_json_only)
        ));

        // Non-429 status, wrong wire, empty attempts, or missing progress -> NotLocalPacing.
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(402), Some(&degraded_overflow)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );
        assert!(!is_local_acp_concurrency_pacing_backoff(
            Some(402),
            Some(&degraded_overflow)
        ));
        assert_eq!(
            classify_local_acp_pacing_backoff(None, Some(&degraded_overflow)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), None),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );

        let wrong_wire = json!({
            "wire": "openai_responses",
            "attempts": [{ "agent": "antigravity", "status": "concurrency_full" }]
        });
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&wrong_wire)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );
        assert!(!is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&wrong_wire)
        ));

        let empty_attempts = make_progress(json!([]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&empty_attempts)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );
        assert!(!is_local_acp_concurrency_pacing_backoff(
            Some(429),
            Some(&empty_attempts)
        ));

        // Also supports `outcome` field fallback if a synthetic fixture uses `outcome` instead of `status`.
        let outcome_field = make_progress(json!([
            { "agent": "antigravity", "outcome": "concurrency_full" },
            { "agent": "opencode", "outcome": "skipped_large_prompt_overflow" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&outcome_field)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );
    }

    #[test]
    fn opencode_large_prompt_skip_timeout_cap_and_single_failure_demotion() {
        let multi = vec![
            fake_desc("antigravity", AcpTransport::StdioAcp, true, false),
            fake_desc("opencode", AcpTransport::StdioAcp, true, false),
        ];
        let opencode_only = vec![fake_desc("opencode", AcpTransport::StdioAcp, true, false)];

        // >= 120 KB skips opencode when at least one non-opencode candidate exists.
        assert!(should_skip_opencode_large_prompt_overflow(
            "opencode",
            ACP_BRAIN_OPENCODE_LARGE_PROMPT_BYTES as u64,
            &multi
        ));
        assert!(should_skip_opencode_large_prompt_overflow(
            "OPENCODE",
            180_000,
            &multi
        ));
        // Below 120 KB keeps medium/small opencode concurrency intact.
        assert!(!should_skip_opencode_large_prompt_overflow(
            "opencode",
            ACP_BRAIN_OPENCODE_LARGE_PROMPT_BYTES as u64 - 1,
            &multi
        ));
        assert!(!should_skip_opencode_large_prompt_overflow(
            "opencode",
            90_000,
            &multi
        ));
        // Never strands a user whose sole candidate is opencode.
        assert!(!should_skip_opencode_large_prompt_overflow(
            "opencode",
            180_000,
            &opencode_only
        ));
        // Never skips non-opencode candidates.
        assert!(!should_skip_opencode_large_prompt_overflow(
            "antigravity",
            180_000,
            &multi
        ));

        // Per-attempt prompt timeout caps opencode at 150s when prompt_bytes >= 64_000
        // ONLY when a fallback ACP sibling remains; sole-survivor opencode gets full 300s.
        assert_eq!(
            acp_brain_prompt_timeout("opencode", ACP_BRAIN_LARGE_PROMPT_BYTES - 1),
            Duration::from_secs(300)
        );
        assert_eq!(
            acp_brain_prompt_timeout("opencode", ACP_BRAIN_LARGE_PROMPT_BYTES),
            Duration::from_secs(150)
        );
        assert_eq!(
            acp_brain_prompt_timeout("opencode", 180_000),
            Duration::from_secs(150)
        );
        assert_eq!(
            acp_brain_prompt_timeout_for_attempt("opencode", 180_000, false),
            Duration::from_secs(300)
        );
        assert_eq!(
            acp_brain_prompt_timeout_for_attempt("opencode", ACP_BRAIN_LARGE_PROMPT_BYTES, false),
            Duration::from_secs(300)
        );
        assert_eq!(
            acp_brain_prompt_timeout("antigravity", 180_000),
            Duration::from_secs(300)
        );
        assert_eq!(
            acp_brain_prompt_timeout("claude", 180_000),
            Duration::from_secs(300)
        );

        // Single failure (timeout / non_json_output / empty_final_text) triggers demotion
        // on prompts >= 100 KB, while smaller prompts still require 2 consecutive failures.
        let one_timeout = [
            ("timeout", Some("ACP prompt timed out after 150s (prompt_bytes=150000)")),
            ("succeeded", Some("brain:inv-prev:prompt_bytes=120000")),
        ];
        let rel = summarize_acp_output_reliability(one_timeout, 150_000);
        assert_eq!(rel.recent_samples, 2);
        assert_eq!(rel.recent_output_failures, 1);
        assert_eq!(rel.consecutive_output_failures, 1);
        assert_eq!(
            rel.penalty_tier_for_prompt(ACP_BRAIN_LARGE_PROMPT_STREAK_DEMOTE_BYTES as u64),
            1
        );
        assert!(rel.is_degraded_for_prompt(150_000));
        assert_eq!(
            rel.penalty_tier_for_prompt(ACP_BRAIN_LARGE_PROMPT_STREAK_DEMOTE_BYTES as u64 - 1),
            0
        );
        assert!(!rel.is_degraded_for_prompt(90_000));

        let tier_after_one = AcpCandidateRoutingTier::for_candidate("gemini_cli", 150_000, rel);
        assert_eq!(tier_after_one.reliability_tier, 1);
        assert!(should_skip_degraded_overflow_candidate(
            tier_after_one,
            150_000,
            true
        ));

        // Real SQLite query includes `timeout` in recent_acp_output_reliability.
        let tmp = tempfile::tempdir().expect("tempdir for timeout reliability sqlite test");
        let fabric = FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open test fabric registry");
        let now_ms = acp_now_unix_ms().max(ACP_BRAIN_RELIABILITY_WINDOW_MS + 60_000);
        fabric
            .db
            .execute(
                "INSERT INTO surface_usage_events(
                     surface, pool_id, lane_kind, outcome, launched_unix_ms, completed_unix_ms, http_status, detail
                 ) VALUES(?1, NULL, ?2, 'timeout', ?3, ?3, NULL, ?4)",
                rusqlite::params![
                    "opencode",
                    SurfaceLaneKind::BrainAcp.as_str(),
                    i64::try_from(now_ms - 10_000).unwrap(),
                    "ACP prompt timed out after 150s (prompt_bytes=180000)",
                ],
            )
            .expect("insert timeout usage event");
        let oc_after_timeout = recent_acp_output_reliability(&fabric, "opencode", now_ms, 180_000);
        assert_eq!(oc_after_timeout.recent_samples, 1);
        assert_eq!(oc_after_timeout.consecutive_output_failures, 1);
        assert_eq!(oc_after_timeout.penalty_tier_for_prompt(180_000), 1);
        let oc_small_after_timeout =
            recent_acp_output_reliability(&fabric, "opencode", now_ms, 12_000);
        assert_eq!(oc_small_after_timeout.recent_samples, 0);
        assert_eq!(oc_small_after_timeout.penalty_tier_for_prompt(12_000), 0);
    }

    #[test]
    fn malformed_or_truncated_decision_envelope_never_extracts_nested_child_objects() {
        // 1. Unescaped double quotes inside reply (even count -> balanced outer braces, invalid JSON).
        let unescaped_even = r#"{"version":5,"invocation":"inv-1","reply":"She said "hello" there","continuation":{"kind":"continue","summary":"next"},"operation":{"kind":"wait"}}"#;
        let out_even = extract_json_object_from_acp_text(unescaped_even, true);
        assert_eq!(out_even, unescaped_even);
        assert!(serde_json::from_str::<Value>(&out_even).is_err());

        // 2. Unescaped double quote inside reply (odd count -> unbalanced braces).
        let unescaped_odd = r#"{"version":5,"invocation":"inv-2","reply":"Height 5" tall","continuation":{"kind":"continue"},"operation":{"kind":"wait"}}"#;
        let out_odd = extract_json_object_from_acp_text(unescaped_odd, true);
        assert_eq!(out_odd, unescaped_odd);
        assert!(serde_json::from_str::<Value>(&out_odd).is_err());

        // 3. Extra closing brace severing the envelope before `continuation` / `operation`.
        let extra_brace_severed = r#"{"version":5,"invocation":"inv-3","reply":"ok","meta":{"a":1}},"continuation":{"kind":"continue"},"operation":{"kind":"wait"}}"#;
        let out_extra_sev = extract_json_object_from_acp_text(extra_brace_severed, true);
        assert_eq!(out_extra_sev, extra_brace_severed);
        assert!(serde_json::from_str::<Value>(&out_extra_sev).is_err());

        let extra_brace_invalid = r#"{"version":5,"invocation":"inv-3b","broken": },"continuation":{"kind":"continue"},"operation":{"kind":"wait"}}"#;
        let out_extra_inv = extract_json_object_from_acp_text(extra_brace_invalid, true);
        assert_eq!(out_extra_inv, extra_brace_invalid);
        assert!(serde_json::from_str::<Value>(&out_extra_inv).is_err());

        // 4. Truncated envelope (e.g. timed-out mid-stream) containing complete nested child objects.
        let truncated = r#"{"version":5,"invocation":"inv-4","continuation":{"kind":"continue","summary":"done"},"operation":{"kind":"reply","body":"partial"#;
        let out_trunc = extract_json_object_from_acp_text(truncated, true);
        assert_eq!(out_trunc, truncated);
        assert!(serde_json::from_str::<Value>(&out_trunc).is_err());

        // 5. Stray non-JSON prose brace BEFORE a valid DecisionV5 object still extracts cleanly.
        let stray_prose_brace =
            "Note: { oops\n{\"version\":5,\"invocation\":\"inv-5\",\"reply\":\"recovered\"}";
        assert_eq!(
            extract_json_object_from_acp_text(stray_prose_brace, true),
            r#"{"version":5,"invocation":"inv-5","reply":"recovered"}"#
        );

        // 6. Prose-surrounded fenced JSON extracts cleanly even when reply contains nested fences.
        let prose_fenced = "Sure, here is the response:\n```json\n{\"version\":5,\"invocation\":\"inv-6\",\"reply\":\"```python\\nprint(1)\\n```\"}\n```\nHope that helps!";
        assert_eq!(
            extract_json_object_from_acp_text(prose_fenced, true),
            r#"{"version":5,"invocation":"inv-6","reply":"```python\nprint(1)\n```"}"#
        );

        assert!(looks_like_json_object_start("{\"version\":5}"));
        assert!(looks_like_json_object_start("{\n  \"version\": 5"));
        assert!(looks_like_json_object_start("{ }"));
        assert!(!looks_like_json_object_start("{ oops"));
        assert!(!looks_like_json_object_start("{not json}"));
        assert!(!looks_like_json_object_start("prose"));
    }

    #[test]
    fn prefer_decision_rejects_unrelated_prose_json_objects() {
        let unrelated_in_prose =
            "Sorry, I cannot comply. Here is an unrelated config: {\"foo\":\"bar\",\"nested\":{\"x\":1}}";
        let out_decision = extract_json_object_from_acp_text(unrelated_in_prose, true);
        assert_eq!(out_decision, unrelated_in_prose);
        assert!(serde_json::from_str::<Value>(&out_decision).is_err());

        // Non-decision custom schema mode (`prefer_decision == false`) still extracts the object.
        assert_eq!(
            extract_json_object_from_acp_text(unrelated_in_prose, false),
            r#"{"foo":"bar","nested":{"x":1}}"#
        );
    }

    #[test]
    fn deterministic_rfc8259_invalid_escape_repair_heals_latex_and_hex_without_mutating_valid_or_quotes() {
        // Heals `\x27`, `\infty`, `\mathbb`, and `\usepackage` inside DecisionV5 strings.
        let broken = r#"{"version":5,"invocation":"inv-esc-1","reply":"don\x27t let \infty in \mathbb{R} break \usepackage{amsmath} or valid \n \"quoted\" \u0027 \\ok"}"#;
        assert!(serde_json::from_str::<Value>(broken).is_err());
        let (repaired, fixes) =
            repair_invalid_json_string_escapes(broken, true).expect("should heal invalid escapes");
        assert_eq!(fixes, 4);
        let parsed: Value = serde_json::from_str(&repaired).expect("repaired JSON must parse");
        assert_eq!(parsed["version"], json!(5));
        assert_eq!(parsed["invocation"], json!("inv-esc-1"));
        assert_eq!(
            parsed["reply"],
            json!("don\\x27t let \\infty in \\mathbb{R} break \\usepackage{amsmath} or valid \n \"quoted\" ' \\ok")
        );

        // End-to-end through `extract_json_object_from_acp_text` (raw and prose-fenced).
        assert_eq!(extract_json_object_from_acp_text(broken, true), repaired);
        let prose_fenced_broken = format!("Here you go:\n```json\n{broken}\n```\nDone.");
        assert_eq!(
            extract_json_object_from_acp_text(&prose_fenced_broken, true),
            repaired
        );

        // Already-valid JSON is never modified (`repair_invalid_json_string_escapes` returns None).
        let already_valid = r#"{"version":5,"invocation":"inv-esc-2","reply":"valid \\x27 \n \"q\" \u00e9"}"#;
        assert!(repair_invalid_json_string_escapes(already_valid, true).is_none());
        assert_eq!(
            extract_json_object_from_acp_text(already_valid, true),
            already_valid
        );

        // Unescaped double quotes are NEVER guessed or mutated.
        let unescaped_quote_plus_hex =
            r#"{"version":5,"invocation":"inv-esc-3","reply":"She said "hi" and \x27"}"#;
        assert!(repair_invalid_json_string_escapes(unescaped_quote_plus_hex, true).is_none());
        assert_eq!(
            extract_json_object_from_acp_text(unescaped_quote_plus_hex, true),
            unescaped_quote_plus_hex
        );

        // `prefer_decision == true` rejects repaired non-decision objects missing version/invocation.
        let non_decision_broken = r#"{"answer":"see \infty"}"#;
        assert!(repair_invalid_json_string_escapes(non_decision_broken, true).is_none());
        let (repaired_custom, custom_fixes) =
            repair_invalid_json_string_escapes(non_decision_broken, false)
                .expect("custom schema mode should repair top-level object");
        assert_eq!(custom_fixes, 1);
        assert_eq!(
            serde_json::from_str::<Value>(&repaired_custom).unwrap()["answer"],
            json!("see \\infty")
        );
    }

    #[test]
    fn check_acp_brain_outcome_terminal_rejects_timeouts_and_non_end_turn_and_prompt_reminds_escaping() {
        let mk = |result: Value| AcpPromptOutcome {
            session_id: "ses-1".to_owned(),
            result,
            notifications: Vec::new(),
            resolved_model: None,
            resolved_model_name: None,
            available_models: Vec::new(),
        };

        // Normal terminal outcomes succeed.
        assert!(check_acp_brain_outcome_terminal(&mk(json!({"stopReason": "end_turn"}))).is_ok());
        assert!(
            check_acp_brain_outcome_terminal(&mk(json!({"stop_reason": "stop_sequence"}))).is_ok()
        );
        assert!(check_acp_brain_outcome_terminal(&mk(json!({}))).is_ok());

        // `timed_out: true` is rejected as `"timeout"` even if `stopReason` is cancelled or end_turn.
        let (tag_to, msg_to) = check_acp_brain_outcome_terminal(&mk(
            json!({"stopReason": "cancelled", "timed_out": true}),
        ))
        .expect_err("timed_out=true must be rejected");
        assert_eq!(tag_to, "timeout");
        assert_eq!(
            classify_acp_failure(&msg_to),
            (Failure::Timeout, "acp_timeout_or_stall")
        );

        // All non-end-turn stopReason / stop_reason values (case-insensitive) are rejected and
        // route to retriable `Failure::Timeout` (never `Failure::Cancelled` or `Completed`).
        for (field, reason, expected_tag) in [
            ("stopReason", "cancelled", "cancelled"),
            ("stopReason", "CANCELLED", "cancelled"),
            ("stop_reason", "canceled", "cancelled"),
            ("stopReason", "refusal", "failed"),
            ("stop_reason", "Error", "failed"),
            ("stopReason", "max_tokens", "failed"),
            ("stop_reason", "MAX_TURN_REQUESTS", "failed"),
        ] {
            let outcome = mk(json!({ field: reason }));
            let (tag, msg) = match check_acp_brain_outcome_terminal(&outcome) {
                Err(e) => e,
                Ok(()) => panic!("expected rejection for {field}={reason}"),
            };
            assert_eq!(tag, expected_tag, "wrong tag for {field}={reason}");
            assert_eq!(
                classify_acp_failure(&msg).0,
                Failure::Timeout,
                "rejected outcome {field}={reason} must map to retriable Failure::Timeout: {msg}"
            );
        }

        // Stateless ACP prompt includes concise RFC-8259 JSON escaping reminder.
        let req = ProviderRequest {
            prompt: "SYSTEM\nSNAPSHOT".to_owned(),
            reusable_prefix_bytes: Some("SYSTEM\n".len()),
            stable_user_prefix_bytes: None,
            user_checkpoint_boundaries: Vec::new(),
            input_history: None,
            images: Vec::new(),
            output_schema: json_object_schema(),
            invocation_id: "inv-escape-reminder".to_owned(),
            max_output_tokens_cap: None,
            preferred_slot_id: None,
        };
        let framed = build_stateless_acp_prompt(&req).expect("framed prompt");
        assert!(framed.contains("RFC-8259"));
        assert!(framed.contains("\\x27"));
        assert!(framed.contains("\\infty"));
        assert!(framed.contains("\\mathbb"));

        // `malformed_decision_json` does NOT trigger streak-1 large-prompt demotion, while
        // prose `non_json_output` still does.
        let malformed_only = [
            (
                "malformed_decision_json",
                Some("ACP agent `antigravity` returned malformed DecisionV5 JSON (prompt_bytes=180000)"),
            ),
            ("succeeded", Some("brain:inv-prev:prompt_bytes=180000")),
        ];
        let rel_malformed = summarize_acp_output_reliability(malformed_only, 180_000);
        assert_eq!(rel_malformed.recent_samples, 1);
        assert_eq!(rel_malformed.recent_output_failures, 0);
        assert_eq!(rel_malformed.penalty_tier_for_prompt(180_000), 0);
        assert_eq!(
            classify_acp_failure(
                "ACP agent `antigravity` returned malformed DecisionV5 JSON (prompt_bytes=180000, raw_final_bytes=28000): invalid escape"
            ),
            (Failure::Protocol, "acp_non_json_output")
        );
    }

    #[test]
    fn exact_velocity_expiry_single_candidate_max_manual_reset_none_and_structured_exclusions() {
        let tmp = tempfile::tempdir().expect("tempdir for velocity expiry test");
        let fabric = FabricRegistry::open(&tmp.path().join("fabric.sqlite"))
            .expect("open test fabric registry");
        let now_ms: u64 = 1_800_000_000_000;
        let now_unix: u64 = now_ms / 1000;

        let base_snap = fabric
            .surface_safety_snapshot(PoolSurfaceKind::Antigravity, None, now_ms)
            .expect("base snapshot");

        // 1. Exact sliding-window velocity expiry uses `next_velocity_slot_unix_ms.div_ceil(1000)`.
        let mut exact_snap = base_snap.clone();
        exact_snap.envelope.max_requests_per_minute = Some(6);
        exact_snap.used_last_minute = 6;
        exact_snap.next_velocity_slot_unix_ms = Some(now_ms + 12_300);
        exact_snap.velocity_capped_window = Some("minute".to_owned());
        let mut exact_state = AcpCandidateState::default();
        apply_safety_snapshot_to_candidate_state(&mut exact_state, &exact_snap, now_ms);
        assert!(exact_state.velocity_capped);
        assert_eq!(exact_state.velocity_capped_window.as_deref(), Some("minute"));
        assert_eq!(exact_state.velocity_used, Some(6));
        assert_eq!(exact_state.velocity_limit, Some(6));
        assert_eq!(exact_state.earliest_retry_unix, Some(now_unix + 13));

        // 2. Fallback 60/300/3600 ONLY when `next_velocity_slot_unix_ms` is `None`.
        let mut fallback_snap = base_snap.clone();
        fallback_snap.envelope.max_requests_per_hour = Some(60);
        fallback_snap.used_last_hour = 60;
        fallback_snap.next_velocity_slot_unix_ms = None;
        fallback_snap.velocity_capped_window = None;
        let mut fallback_state = AcpCandidateState::default();
        apply_safety_snapshot_to_candidate_state(&mut fallback_state, &fallback_snap, now_ms);
        assert!(fallback_state.velocity_capped);
        assert_eq!(fallback_state.velocity_capped_window.as_deref(), Some("hour"));
        assert_eq!(fallback_state.earliest_retry_unix, Some(now_unix + 300));

        // 3. Single-candidate blockers combine with `.max()` (wait until ALL blockers clear).
        let mut multi_blocker_snap = base_snap.clone();
        multi_blocker_snap.health = PoolHealthState::Cooldown {
            reset_at_unix: now_unix + 180,
            reason: "upstream cooldown".to_owned(),
        };
        multi_blocker_snap.envelope.max_requests_per_minute = Some(6);
        multi_blocker_snap.used_last_minute = 6;
        multi_blocker_snap.next_velocity_slot_unix_ms = Some((now_unix + 25) * 1000);
        multi_blocker_snap.velocity_capped_window = Some("minute".to_owned());
        let mut multi_state = AcpCandidateState::default();
        apply_safety_snapshot_to_candidate_state(&mut multi_state, &multi_blocker_snap, now_ms);
        assert!(!multi_state.routable);
        assert_eq!(multi_state.unroutable_reason, Some("cooldown"));
        assert!(multi_state.velocity_capped);
        assert_eq!(multi_state.earliest_retry_unix, Some(now_unix + 180));

        // Reverse order: velocity cap (now + 900) exceeds cooldown (now + 120) -> max = now + 900.
        multi_blocker_snap.health = PoolHealthState::RateLimited {
            retry_after_unix: now_unix + 120,
        };
        multi_blocker_snap.next_velocity_slot_unix_ms = Some((now_unix + 900) * 1000);
        let mut multi_state_rev = AcpCandidateState::default();
        apply_safety_snapshot_to_candidate_state(&mut multi_state_rev, &multi_blocker_snap, now_ms);
        assert_eq!(multi_state_rev.unroutable_reason, Some("upstream_rate_limited"));
        assert_eq!(multi_state_rev.earliest_retry_unix, Some(now_unix + 900));

        // 4. `circuit_requires_manual_reset == true` leaves `earliest_retry_unix == None` even if
        //    the candidate is ALSO velocity-capped.
        let mut manual_cb_snap = base_snap.clone();
        manual_cb_snap.health = PoolHealthState::CircuitOpen {
            tripped_unix: now_unix - 10,
            reset_at_unix: now_unix + 21_600,
            trip_count: 1,
            requires_manual_reset: true,
            reason: "captcha challenge".to_owned(),
        };
        manual_cb_snap.envelope.max_requests_per_minute = Some(6);
        manual_cb_snap.used_last_minute = 6;
        manual_cb_snap.next_velocity_slot_unix_ms = Some((now_unix + 45) * 1000);
        let mut manual_state = AcpCandidateState::default();
        apply_safety_snapshot_to_candidate_state(&mut manual_state, &manual_cb_snap, now_ms);
        assert!(manual_state.circuit_open);
        assert!(manual_state.circuit_requires_manual_reset);
        assert_eq!(manual_state.earliest_retry_unix, None);

        // 5. Exact unroutable health mappings.
        for (health, expected_reason) in [
            (
                PoolHealthState::Exhausted {
                    reset_at_unix: now_unix + 500,
                },
                "upstream_exhausted",
            ),
            (
                PoolHealthState::RateLimited {
                    retry_after_unix: now_unix + 100,
                },
                "upstream_rate_limited",
            ),
            (
                PoolHealthState::Cooldown {
                    reset_at_unix: now_unix + 180,
                    reason: "429".to_owned(),
                },
                "cooldown",
            ),
            (PoolHealthState::Unauthenticated, "unauthenticated"),
            (
                PoolHealthState::Disconnected {
                    since_unix: now_unix - 60,
                    reason: "eof".to_owned(),
                },
                "disconnected",
            ),
        ] {
            let mut s = base_snap.clone();
            s.health = health;
            let mut st = AcpCandidateState::default();
            apply_safety_snapshot_to_candidate_state(&mut st, &s, now_ms);
            assert!(!st.routable);
            assert_eq!(st.unroutable_reason, Some(expected_reason));
        }

        // 6. Across DIFFERENT candidates, `plan_acp_brain_candidates_from` keeps `.min()` and
        //    emits structured `local_velocity_cap` & exact `unroutable_reason` exclusions.
        let agents = vec![
            fake_desc("antigravity", AcpTransport::StdioAcp, true, false),
            fake_desc("gemini_cli", AcpTransport::StdioAcp, true, false),
        ];
        let mut states = HashMap::new();
        states.insert("antigravity".to_owned(), exact_state);
        let mut gem_state = AcpCandidateState::default();
        let mut gem_snap = base_snap;
        gem_snap.health = PoolHealthState::Exhausted {
            reset_at_unix: now_unix + 600,
        };
        apply_safety_snapshot_to_candidate_state(&mut gem_state, &gem_snap, now_ms);
        states.insert("gemini_cli".to_owned(), gem_state);

        let plan = plan_acp_brain_candidates_from(&agents, None, false, 0, &states);
        assert!(plan.eligible.is_empty());
        assert_eq!(plan.earliest_retry_unix, Some(now_unix + 13));
        let agy_ex = plan
            .exclusion_reasons
            .iter()
            .find(|e| e["agent"] == "antigravity")
            .expect("antigravity exclusion");
        assert_eq!(agy_ex["reason"], "local_velocity_cap");
        assert_eq!(agy_ex["window"], "minute");
        assert_eq!(agy_ex["used"], json!(6));
        assert_eq!(agy_ex["limit"], json!(6));
        assert_eq!(agy_ex["retry_after_unix"], json!(now_unix + 13));

        let gem_ex = plan
            .exclusion_reasons
            .iter()
            .find(|e| e["agent"] == "gemini_cli")
            .expect("gemini_cli exclusion");
        assert_eq!(gem_ex["reason"], "upstream_exhausted");
        assert_eq!(gem_ex["retry_after_unix"], json!(now_unix + 600));
    }

    #[test]
    fn classifies_local_acp_pacing_backoff_for_excluded_and_velocity_attempts() {
        let mk_excluded = |excluded: Value| {
            json!({
                "profile": "provider-stream-progress-v1",
                "wire": "acp_stdio",
                "response_completed": false,
                "excluded": excluded,
            })
        };
        let mk_attempts = |attempts: Value| {
            json!({
                "profile": "provider-stream-progress-v1",
                "wire": "acp_stdio",
                "response_completed": false,
                "attempts": attempts,
            })
        };

        // 1. Excluded: pure `local_velocity_cap` (+ `disabled`) -> SuppressFriction.
        let local_cap_only = mk_excluded(json!([
            { "agent": "antigravity", "reason": "local_velocity_cap", "window": "hour", "used": 60, "limit": 60, "retry_after_unix": 1_800_000_030 },
            { "agent": "claude", "reason": "disabled" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&local_cap_only)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );

        // 2. Excluded: all-upstream -> NotLocalPacing.
        let all_upstream = mk_excluded(json!([
            { "agent": "antigravity", "reason": "upstream_rate_limited" },
            { "agent": "gemini_cli", "reason": "upstream_exhausted" },
            { "agent": "opencode", "reason": "cooldown" },
            { "agent": "claude", "reason": "unauthenticated" },
            { "agent": "codex", "reason": "disconnected" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&all_upstream)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );

        // 3. Excluded: mixed (`local_velocity_cap` + known upstream exclusions) -> SuppressFriction.
        let mixed_excluded = mk_excluded(json!([
            { "agent": "antigravity", "reason": "local_velocity_cap", "window": "hour" },
            { "agent": "gemini_cli", "reason": "upstream_rate_limited" },
            { "agent": "opencode", "reason": "cooldown" },
            { "agent": "claude", "reason": "disabled" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&mixed_excluded)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );

        // 4. Excluded: empty, non-object, disabled-only, or unknown reason (even alongside
        //    `local_velocity_cap`) -> fail-closed NotLocalPacing.
        for bad_excluded in [
            mk_excluded(json!([])),
            mk_excluded(json!(["not_an_object"])),
            mk_excluded(json!([{ "agent": "claude", "reason": "disabled" }])),
            mk_excluded(json!([
                { "agent": "antigravity", "reason": "local_velocity_cap" },
                { "agent": "opencode", "reason": "mystery_reason" }
            ])),
            mk_excluded(json!([{ "agent": "antigravity" }])),
        ] {
            assert_eq!(
                classify_local_acp_pacing_backoff(Some(429), Some(&bad_excluded)),
                SyntheticAcp429BackoffDisposition::NotLocalPacing,
                "excluded payload must fail closed: {bad_excluded}"
            );
        }

        // 5. Empty `attempts: []` falls back to inspecting `excluded`.
        let empty_attempts_with_excluded = json!({
            "profile": "provider-stream-progress-v1",
            "wire": "acp_stdio",
            "attempts": [],
            "excluded": [
                { "agent": "antigravity", "reason": "velocity_capped" }
            ]
        });
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&empty_attempts_with_excluded)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );

        // 6. Attempts: `velocity_budget_exhausted`, `local_velocity_cap`, `velocity_capped`,
        //    and `malformed_decision_json` paired with local pacing -> SuppressFriction.
        let vel_attempts = mk_attempts(json!([
            { "agent": "antigravity", "status": "velocity_budget_exhausted", "window": "hour", "used": 60, "limit": 60, "retry_after_ms": 4200 },
            { "agent": "opencode", "status": "malformed_decision_json" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&vel_attempts)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );

        // 7. Attempts: `lease_denied` velocity budget vs upstream quota/exhausted.
        let lease_vel = mk_attempts(json!([
            { "agent": "antigravity", "status": "lease_denied", "detail": "surface 'antigravity' velocity budget exhausted (60/60 in hour)" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&lease_vel)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );

        let lease_quota = mk_attempts(json!([
            { "agent": "antigravity", "status": "lease_denied", "detail": "surface 'antigravity' quota exhausted" }
        ]));
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&lease_quota)),
            SyntheticAcp429BackoffDisposition::NotLocalPacing
        );

        // 8. Runtime fallback with non-quota `attempts` + `excluded: [local_velocity_cap]`.
        let runtime_fallback_local_cap = json!({
            "profile": "provider-stream-progress-v1",
            "wire": "acp_stdio",
            "attempts": [
                { "agent": "opencode", "status": "non_json_output" }
            ],
            "excluded": [
                { "agent": "antigravity", "reason": "local_velocity_cap", "window": "hour" }
            ]
        });
        assert_eq!(
            classify_local_acp_pacing_backoff(Some(429), Some(&runtime_fallback_local_cap)),
            SyntheticAcp429BackoffDisposition::SuppressFriction
        );
    }

    #[test]
    fn healthy_opencode_non_json_with_cooling_excluded_peers_routes_to_503_not_429() {
        let now_unix: u64 = 1_800_000_000;
        let two_and_half_hours: u64 = 9_000;
        let agents = vec![
            fake_desc("antigravity", AcpTransport::StdioAcp, true, false),
            fake_desc("claude", AcpTransport::StdioAcp, true, false),
            fake_desc("opencode", AcpTransport::StdioAcp, true, false),
        ];
        let mut states = HashMap::new();
        for cooling_id in ["antigravity", "claude"] {
            states.insert(
                cooling_id.to_owned(),
                AcpCandidateState {
                    routable: false,
                    unroutable_reason: Some("cooldown"),
                    earliest_retry_unix: Some(now_unix + two_and_half_hours),
                    ..Default::default()
                },
            );
        }
        states.insert("opencode".to_owned(), AcpCandidateState::default());

        let plan = plan_acp_brain_candidates_from(&agents, None, false, 16_000, &states);
        assert_eq!(plan.eligible.len(), 1);
        assert_eq!(plan.eligible[0].id, "opencode");
        assert_eq!(plan.earliest_retry_unix, Some(now_unix + two_and_half_hours));

        let has_cooling_plan_peer = plan.earliest_retry_unix.is_some();
        assert!(has_cooling_plan_peer);

        // Healthy opencode produced `non_json_output` with no runtime throttle and no local busy
        // fallback: MUST return false so dispatch_guarded routes to synthetic HTTP 503 fast-retry
        // rather than a 2.5h 429 `acp_all_surfaces_cooling` sleep.
        assert!(!should_return_retriable_acp_throttle_for_turn(
            false,
            true,
            false,
            true,
            false,
            has_cooling_plan_peer,
        ));
        // If a runtime peer actually hit throttle or local busy on this turn, 429 retry remains true.
        assert!(should_return_retriable_acp_throttle_for_turn(
            true,
            true,
            false,
            true,
            false,
            has_cooling_plan_peer,
        ));
        assert!(should_return_retriable_acp_throttle_for_turn(
            false,
            true,
            true,
            true,
            false,
            has_cooling_plan_peer,
        ));
    }

    #[test]
    fn hardened_extractor_handles_two_fences_severed_after_prose_non_json_braces_and_expanded_stop_reasons() {
        // 1. Two separate fenced blocks: do NOT strip opening fence of block 1 and closing fence of block 2.
        let two_fences = "```python\nprint(\"hello\")\n```\n\nHere is the DecisionV5 JSON:\n```json\n{\"version\":5,\"invocation\":\"inv-two-fence\",\"reply\":\"ok\"}\n```";
        assert_eq!(strip_optional_think_and_fence(two_fences), two_fences);
        assert_eq!(
            extract_json_object_from_acp_text(two_fences, true),
            r#"{"version":5,"invocation":"inv-two-fence","reply":"ok"}"#
        );

        // Single fenced JSON containing escaped inner code fences still unwraps cleanly.
        let single_fence_with_nested = "```json\n{\"version\":5,\"invocation\":\"inv-single\",\"reply\":\"```python\\nprint(1)\\n```\"}\n```";
        assert_eq!(
            strip_optional_think_and_fence(single_fence_with_nested),
            r#"{"version":5,"invocation":"inv-single","reply":"```python\nprint(1)\n```"}"#
        );

        // 2. Severed JSON after prose (`start > 0`) MUST be rejected instead of adopting a truncated prefix.
        let severed_after_prose = "Sure, here is the decision:\n{\"version\":5,\"invocation\":\"inv-sev-prose\",\"reply\":\"ok\",\"meta\":{\"a\":1}},\"continuation\":{\"kind\":\"continue\"},\"operation\":{\"kind\":\"wait\"}}";
        let out_sev = extract_json_object_from_acp_text(severed_after_prose, true);
        assert_eq!(out_sev, severed_after_prose);
        assert!(serde_json::from_str::<Value>(&out_sev).is_err());

        // 3. >64 non-JSON `{` braces (e.g. LaTeX prose) do NOT burn the 64-probe cap.
        let mut many_non_json_braces = String::new();
        for i in 0..80 {
            many_non_json_braces.push_str(&format!("\\mathbb{{R}}_{{{i}}} "));
        }
        many_non_json_braces
            .push_str(r#"{"version":5,"invocation":"inv-after-80-braces","reply":"found"}"#);
        assert_eq!(
            extract_json_object_from_acp_text(&many_non_json_braces, true),
            r#"{"version":5,"invocation":"inv-after-80-braces","reply":"found"}"#
        );

        // 4. `repair_invalid_json_string_escapes` aligns with `select_json_candidate`:
        // accepts objects containing `"version"` OR `"invocation"` when `prefer_decision == true`.
        let version_only = r#"{"version":5,"reply":"see \infty"}"#;
        let (rep_ver, fixes_ver) =
            repair_invalid_json_string_escapes(version_only, true).expect("version-only repair");
        assert_eq!(fixes_ver, 1);
        assert_eq!(serde_json::from_str::<Value>(&rep_ver).unwrap()["version"], json!(5));

        let inv_only = r#"{"invocation":"inv-only","reply":"don\x27t"}"#;
        let (rep_inv, fixes_inv) =
            repair_invalid_json_string_escapes(inv_only, true).expect("invocation-only repair");
        assert_eq!(fixes_inv, 1);
        assert_eq!(
            serde_json::from_str::<Value>(&rep_inv).unwrap()["invocation"],
            json!("inv-only")
        );

        // 5. Expanded `check_acp_brain_outcome_terminal` denylist rejects all incomplete stopReasons.
        let mk = |result: Value| AcpPromptOutcome {
            session_id: "ses-deny".to_owned(),
            result,
            notifications: Vec::new(),
            resolved_model: None,
            resolved_model_name: None,
            available_models: Vec::new(),
        };
        for (field, reason, expected_tag) in [
            ("stopReason", "length", "failed"),
            ("stop_reason", "LENGTH", "failed"),
            ("stopReason", "content_filter", "failed"),
            ("stop_reason", "interrupted", "failed"),
            ("stopReason", "timeout", "timeout"),
            ("stop_reason", "TIMED_OUT", "timeout"),
            ("stopReason", "tool_use", "failed"),
            ("stop_reason", "Tool_Use", "failed"),
        ] {
            let (tag, msg) = check_acp_brain_outcome_terminal(&mk(json!({ field: reason })))
                .expect_err("expanded denylist stopReason must be rejected");
            assert_eq!(tag, expected_tag, "wrong tag for {field}={reason}");
            assert_eq!(
                classify_acp_failure(&msg).0,
                Failure::Timeout,
                "rejected {field}={reason} must classify as retriable Timeout: {msg}"
            );
        }

        // 6. DecisionV5 tail reminder appears at the end of `build_stateless_acp_prompt`.
        let dec_req = ProviderRequest {
            prompt: "SYSTEM\nPAYLOAD".to_owned(),
            reusable_prefix_bytes: Some("SYSTEM\n".len()),
            stable_user_prefix_bytes: None,
            user_checkpoint_boundaries: Vec::new(),
            input_history: None,
            images: Vec::new(),
            output_schema: json_object_schema(),
            invocation_id: "inv-tail-reminder".to_owned(),
            max_output_tokens_cap: None,
            preferred_slot_id: None,
        };
        let framed_dec = build_stateless_acp_prompt(&dec_req).expect("decision framed prompt");
        let snapshot_pos = framed_dec
            .find("[TURN SNAPSHOT]")
            .expect("snapshot section");
        let reminder_pos = framed_dec
            .find("Reminder: reply ONLY with 1 raw JSON object having ONLY the 10 DecisionV5 keys")
            .expect("tail reminder");
        assert!(reminder_pos > snapshot_pos);

        let custom_req = ProviderRequest {
            output_schema: json!({
                "type": "object",
                "properties": { "answer": { "type": "string" } },
                "required": ["answer"]
            }),
            ..dec_req
        };
        let framed_custom = build_stateless_acp_prompt(&custom_req).expect("custom framed prompt");
        assert!(!framed_custom.contains("having ONLY the 10 DecisionV5 keys"));
    }

    #[test]
    fn extract_acp_http_status_recognizes_gemini_grpc_unavailable_and_nested_codes() {
        // Standard Gemini / Google gRPC error where `"status":"UNAVAILABLE"` precedes or follows `"code":503`.
        let grpc_503 = r#"ACP RPC error (id=3): {"error":{"status":"UNAVAILABLE","code":503,"message":"The model is overloaded. Please try again later."}}"#;
        assert_eq!(extract_acp_http_status(grpc_503), Some(503));

        // Nested JSON-RPC outer `"code":-32603` must NOT mask inner HTTP `"code":503` or `"code":429`.
        let nested_503 = r#"ACP RPC error (id=4): {"code":-32603,"message":"Internal error","data":{"error":{"code":503,"status":"UNAVAILABLE"}}}"#;
        assert_eq!(extract_acp_http_status(nested_503), Some(503));

        let nested_429 = r#"ACP RPC error (id=5): {"code":-32603,"data":{"error":{"status":"RESOURCE_EXHAUSTED","code":429,"message":"quota exceeded"}}}"#;
        assert_eq!(extract_acp_http_status(nested_429), Some(429));

        // 401 UNAUTHENTICATED classifies as `"unauthenticated"` rather than `"failed"`.
        let grpc_401 = r#"ACP RPC error: {"error":{"status":"UNAUTHENTICATED","code":401,"message":"Invalid credentials"}}"#;
        assert_eq!(extract_acp_http_status(grpc_401), Some(401));
        let meta_401 = parse_acp_error_metadata(grpc_401, 1_800_000_000);
        assert_eq!(meta_401.http_status, Some(401));
        assert_eq!(meta_401.outcome_tag, "unauthenticated");

        // Status-only gRPC payloads without numeric `"code"` still map cleanly.
        assert_eq!(
            extract_acp_http_status(r#"{"error":{"status":"UNAVAILABLE","message":"high demand"}}"#),
            Some(503)
        );
        assert_eq!(
            extract_acp_http_status(r#"{"error":{"status":"RESOURCE_EXHAUSTED"}}"#),
            Some(429)
        );
        assert_eq!(
            extract_acp_http_status(r#"{"error":{"status":"UNAUTHENTICATED"}}"#),
            Some(401)
        );
        assert_eq!(
            extract_acp_http_status(r#"{"error":{"status":"PERMISSION_DENIED"}}"#),
            Some(403)
        );
        assert_eq!(
            extract_acp_http_status(r#"{"error":{"status":"DEADLINE_EXCEEDED"}}"#),
            Some(504)
        );
        assert_eq!(
            extract_acp_http_status(r#"{"status":"ok","message":"unrelated"}"#),
            None
        );

        // Oversized carrier output classifies cleanly as Protocol / acp_oversized_output.
        assert_eq!(
            classify_acp_failure(
                "ACP agent `opencode` exceeded maximum carrier output size (262144 bytes; prompt_bytes=12000)"
            ),
            (Failure::Protocol, "acp_oversized_output")
        );
    }

    #[test]
    fn summarize_output_schema_constraints_emits_birth_beat1_and_beat2_guidance() {
        let mut beat1_schema = crate::neural::protocol::local_llm_decision_schema(
            &crate::neural::protocol::LocalLlmSchemaContext {
                active: false,
                accepted: false,
                has_birth_candidate: false,
                context_recovery: false,
            },
        );
        crate::neural::protocol::stamp_invocation_const(&mut beat1_schema, "call-birth-1");
        let beat1_summary = summarize_output_schema_constraints(&beat1_schema)
            .expect("beat 1 schema must emit constraints");
        assert!(beat1_summary.contains("Beat 1 birth requirement"));
        assert!(beat1_summary.contains("persona.initialize"));
        assert!(beat1_summary.contains("call-birth-1"));
        assert!(!beat1_summary.contains("Beat 2"));

        let mut beat2_schema = crate::neural::protocol::local_llm_decision_schema(
            &crate::neural::protocol::LocalLlmSchemaContext {
                active: false,
                accepted: false,
                has_birth_candidate: true,
                context_recovery: false,
            },
        );
        crate::neural::protocol::stamp_invocation_const(&mut beat2_schema, "call-birth-2");
        let beat2_summary = summarize_output_schema_constraints(&beat2_schema)
            .expect("beat 2 schema must emit constraints");
        assert!(beat2_summary.contains("Beat 2 adoption gate"));
        assert!(beat2_summary.contains("\"activate\""));
        assert!(beat2_summary.contains("persona.initialize"));
        assert!(!beat2_summary.contains("Beat 1 birth requirement"));

        let req = ProviderRequest {
            prompt: "BIRTH_CONTRACT\n{}".to_owned(),
            reusable_prefix_bytes: Some("BIRTH_CONTRACT\n".len()),
            stable_user_prefix_bytes: None,
            user_checkpoint_boundaries: Vec::new(),
            input_history: None,
            images: Vec::new(),
            output_schema: beat1_schema,
            invocation_id: "call-birth-1".to_owned(),
            max_output_tokens_cap: None,
            preferred_slot_id: None,
        };
        let framed = build_stateless_acp_prompt(&req).expect("framed beat 1 prompt");
        assert!(framed.contains("[OUTPUT SCHEMA CONSTRAINTS]"));
        assert!(framed.contains("Beat 1 birth requirement"));
    }
}
