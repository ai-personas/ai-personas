//! Fresh inference after an observed transport or temporary service failure. This never retries an
//! external operation or adopts an incomplete provider response.
use super::{failure, now, store, Result};
use crate::provider::{Failure, ProviderError, ReportedTerminalStatus};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// Cap automatic fresh-inference retries during sustained provider outages.
/// Across BACKOFF_SECONDS (&[5, 10, 20, 40, 60, 120, 300]), 12 consecutive
/// recovery attempts span ~35-40 minutes before pausing for operator attention.
pub const MAX_CONSECUTIVE_RECOVERY_ATTEMPTS: u64 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleOutcome {
    NotEligible,
    Scheduled,
    Exhausted {
        consecutive_failures: u64,
        max_attempts: u64,
        cause: &'static str,
    },
}

fn is_error_event_diagnostic(d: &crate::provider::StreamDiagnostic) -> bool {
    d.stage == "event"
        && matches!(
            d.event_type,
            Some("error" | "response.error" | "response.failed")
        )
        && matches!(
            d.rule,
            "provider_error" | "provider_failed" | "remote_or_unsupported_output"
        )
        && d.remote_error_code != Some("insufficient_quota")
        && d.remote_error_type != Some("insufficient_quota")
}

fn temporary_overload_http_error(d: &crate::provider::HttpErrorDiagnostic) -> bool {
    matches!(
        d.error_type,
        Some(
            "service_unavailable_error"
                | "server_error"
                | "rate_limit_error"
                | "overloaded_error"
                | "api_error"
        )
    )
}

fn temporary_overload(d: &crate::provider::StreamDiagnostic) -> bool {
    is_error_event_diagnostic(d)
        && (matches!(
            d.remote_error_code,
            Some("server_is_overloaded" | "server_error" | "rate_limit_exceeded" | "slow_down")
        ) || matches!(
            d.remote_error_type,
            Some(
                "service_unavailable_error"
                    | "server_error"
                    | "rate_limit_error"
                    | "overloaded_error"
                    | "api_error"
            )
        ))
}

fn premature_stream_eof(d: &crate::provider::StreamDiagnostic) -> bool {
    d.stage == "stream_eof" && d.rule == "eof_unfinished_or_uncompleted"
}

fn non_retryable_http_error(d: &crate::provider::HttpErrorDiagnostic) -> bool {
    // Rely primarily on canonical `error_type` / `error_code` normalized by
    // `provider::http_error`, keeping only minimal un-normalized hard-quota signals.
    let hard_quota_message = d.message.as_deref().is_some_and(|msg| {
        let lower = msg.to_ascii_lowercase();
        lower.contains("free-models-per-day")
            || lower.contains("insufficient credits")
            || lower.contains("compute_units_exhausted")
    });
    hard_quota_message
        || matches!(
            d.error_type,
            Some(
                "insufficient_quota"
                    | "authentication_error"
                    | "permission_error"
                    | "invalid_request_error"
                    | "billing_error"
                    | "request_too_large"
                    | "not_found_error"
                    | "exceed_context_size_error"
            )
        )
        || matches!(
            d.error_code,
            Some(
                "insufficient_quota"
                    | "invalid_api_key"
                    | "model_not_found"
                    | "context_length_exceeded"
                    | "exceed_context_size_error"
                    | "unsupported_parameter"
                    | "unknown_parameter"
                    | "invalid_value"
                    | "invalid_encrypted_content"
            )
        )
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_http_date_unix(raw: &str) -> Option<i64> {
    // RFC 7231 IMF-fixdate: "Wed, 21 Oct 2015 07:28:00 GMT"
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 6 {
        return None;
    }
    if !parts[5].eq_ignore_ascii_case("GMT") && !parts[5].eq_ignore_ascii_case("UTC") {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month: i64 = match parts[2].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=31).contains(&day) {
        return None;
    }
    let mut hms = parts[4].split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    if hms.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    days.checked_mul(86_400)?
        .checked_add(hour * 3600 + min * 60 + sec)
}

fn parse_retry_after_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let numeric = trimmed
        .strip_suffix("ms")
        .or_else(|| trimmed.strip_suffix("MS"))
        .unwrap_or(trimmed)
        .trim();
    if let Ok(ms) = numeric.parse::<u64>() {
        return Some(
            i64::try_from(ms.saturating_add(999) / 1000)
                .unwrap_or(3600)
                .clamp(1, 3600),
        );
    }
    let ms: f64 = numeric.parse().ok()?;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    Some((ms / 1000.0).ceil().clamp(1.0, 3600.0) as i64)
}

fn parse_retry_after_header(raw: &str, current_unix: i64) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(ms_str) = lower.strip_suffix("ms") {
        let ms: f64 = ms_str.trim().parse().ok()?;
        if ms.is_finite() && ms >= 0.0 {
            return Some((ms / 1000.0).ceil().clamp(1.0, 3600.0) as i64);
        }
        return None;
    }
    if let Some(s_str) = lower.strip_suffix('s') {
        if let Ok(secs) = s_str.trim().parse::<f64>() {
            if secs.is_finite() && secs >= 0.0 {
                return Some(secs.ceil().clamp(1.0, 3600.0) as i64);
            }
        }
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(i64::try_from(secs).unwrap_or(3600).clamp(1, 3600));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some(secs.ceil().clamp(1.0, 3600.0) as i64);
        }
    }
    let target_unix = parse_http_date_unix(trimmed)?;
    let delta = target_unix.saturating_sub(current_unix);
    (delta > 0).then(|| delta.clamp(1, 3600))
}

fn rate_limit_retry_after_seconds(
    rate_limit: &crate::provider::RateLimitDiagnostic,
    current_unix: i64,
) -> Option<i64> {
    let mut best: Option<i64> = None;
    let mut consider = |candidate: Option<i64>| {
        if let Some(secs) = candidate {
            let clamped = secs.clamp(1, 3600);
            best = Some(best.map_or(clamped, |prev| prev.max(clamped)));
        }
    };
    if let Some(raw) = rate_limit.retry_after.as_deref() {
        consider(parse_retry_after_header(raw, current_unix));
    }
    if let Some(secs) = rate_limit.retry_after_seconds {
        consider(Some(i64::try_from(secs).unwrap_or(3600)));
    }
    if let Some(raw_ms) = rate_limit.retry_after_ms.as_deref() {
        consider(parse_retry_after_ms(raw_ms));
    }
    best
}

pub(in crate::neural) fn apply_deterministic_jitter(
    base_delay: i64,
    actor: &str,
    invocation: &str,
    failures: u64,
) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(actor.as_bytes());
    mix(invocation.as_bytes());
    mix(&failures.to_le_bytes());
    let max_extra = base_delay.saturating_mul(20) / 100;
    let extra = if max_extra > 0 {
        let span = u64::try_from(max_extra).unwrap_or(0).saturating_add(1);
        i64::try_from(hash % span).unwrap_or(0)
    } else {
        0
    };
    base_delay.saturating_add(extra)
}

/// If the host wall clock stepped backward after `stored_not_before` was written
/// (`stored_not_before - current_unix > delay_seconds`), anchor a monotonic
/// `Instant` deadline scoped to `(db_identity, invocation_key, stored_not_before)`
/// so repeated backward jumps cannot stretch backoff and NTP forward steps never
/// prematurely expire the remaining wait.
fn clamp_backward_clock_deadline(
    db: &Connection,
    invocation_key: &str,
    stored_not_before: i64,
    delay_seconds: i64,
    current_unix: i64,
) -> i64 {
    static DEADLINES: OnceLock<Mutex<BTreeMap<(String, String, i64), Instant>>> = OnceLock::new();
    const MAX_ENTRIES: usize = 1024;
    const MAX_MONO_WAIT_SECS: u64 = 86_400 * 365 * 10;

    let max_wait = delay_seconds.max(0);
    if stored_not_before.saturating_sub(current_unix) <= max_wait && DEADLINES.get().is_none() {
        return stored_not_before;
    }
    let now_mono = Instant::now();
    let key = (
        db.path()
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("mem:{:p}", db)),
        invocation_key.to_owned(),
        stored_not_before,
    );
    let mut map = DEADLINES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let deadline = if let Some(&existing) = map.get(&key) {
        existing
    } else if stored_not_before.saturating_sub(current_unix) > max_wait {
        if map.len() >= MAX_ENTRIES {
            if let Some(oldest) = map.iter().min_by_key(|(_, &d)| d).map(|(k, _)| k.clone()) {
                map.remove(&oldest);
            }
        }
        let d = now_mono
            .checked_add(Duration::from_secs(
                u64::try_from(max_wait).unwrap_or(0).min(MAX_MONO_WAIT_SECS),
            ))
            .unwrap_or(now_mono);
        map.insert(key, d);
        d
    } else {
        return stored_not_before;
    };
    let rem = deadline.saturating_duration_since(now_mono);
    let rem_secs = i64::try_from(
        rem.as_secs()
            .saturating_add(u64::from(rem.subsec_nanos() > 0)),
    )
    .unwrap_or(max_wait)
    .min(max_wait);
    current_unix.saturating_add(rem_secs).min(stored_not_before)
}

fn scheduled_with_seq(db: &Connection, invocation: &str) -> Result<Option<(i64, Value)>> {
    let row: Option<(i64, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT seq, digest FROM events WHERE invocation=?1 AND kind='inference_recovery_scheduled' ORDER BY seq DESC LIMIT 1",
        )?;
        stmt.query_row([invocation], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
    };
    row.map(|(seq, digest)| Ok((seq, store::object(db, &digest)?)))
        .transpose()
}

pub fn scheduled(db: &Connection, invocation: &str) -> Result<Option<Value>> {
    Ok(scheduled_with_seq(db, invocation)?.map(|(_, value)| value))
}

/// Return the latest non-reset standalone pre-prepare recovery event
/// (`invocation IS NULL`) for `actor` anchored at or after `min_invocation_rowid`,
/// as `(event_seq, failed_work, event_body)`.
pub(in crate::neural) fn latest_standalone_pre_prepare_recovery(
    db: &Connection,
    current_work: Option<&str>,
    actor: &str,
    min_invocation_rowid: i64,
) -> Result<Option<(i64, String, Value)>> {
    let pre_prepare: Option<(i64, String, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT seq, work, digest FROM events
             WHERE actor = 'runtime'
               AND target = ?1
               AND kind = 'inference_recovery_scheduled'
               AND invocation IS NULL
             ORDER BY seq DESC LIMIT 1",
        )?;
        stmt.query_row([actor], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?
    };
    let Some((seq, failed_work, digest)) = pre_prepare else {
        return Ok(None);
    };
    let rec: Value = store::object(db, &digest)?;
    let anchored_rowid = rec["after_invocation_rowid"].as_i64().unwrap_or(-1);
    if anchored_rowid < min_invocation_rowid {
        return Ok(None);
    }
    if operator_reset_seq(db, &failed_work, actor)? > seq {
        return Ok(None);
    }
    if let Some(work) = current_work {
        if work != failed_work && operator_reset_seq(db, work, actor)? > seq {
            return Ok(None);
        }
    }
    Ok(Some((seq, failed_work, rec)))
}

/// A later invocation supersedes this scheduling observation. It does not erase
/// the failed attempt, its usage, or the original recovery event.
pub fn pending(db: &Connection, actor: &str) -> Result<Option<Value>> {
    pending_for_work(db, None, actor)
}

/// Like `pending`, also clearing backoff when an operator reset occurred on
/// `current_work` (in addition to the failed attempt's original work).
pub(in crate::neural) fn pending_for_work(
    db: &Connection,
    current_work: Option<&str>,
    actor: &str,
) -> Result<Option<Value>> {
    let latest: Option<(String, i64, String, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT id, rowid, work, state FROM invocations
             WHERE actor=?1
               AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
               AND state NOT GLOB 'probe_*'
               AND state NOT IN ('abandoned_preparation', 'canceled_response')
             ORDER BY rowid DESC LIMIT 1",
        )?;
        stmt.query_row([actor], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?
    };
    let latest_inv_rowid = latest.as_ref().map_or(0_i64, |(_, rowid, _, _)| *rowid);

    // Check pre-prepare transient setup recovery events (`invocation IS NULL`)
    // that have not been superseded by a subsequent non-abandoned invocation.
    if let Some((seq, failed_work, mut rec)) =
        latest_standalone_pre_prepare_recovery(db, current_work, actor, latest_inv_rowid)?
    {
        if let (Some(stored_not_before), Some(delay_seconds)) = (
            rec["not_before_unix"].as_i64(),
            rec["delay_seconds"].as_i64(),
        ) {
            let effective = clamp_backward_clock_deadline(
                db,
                &format!("pre_prepare:{failed_work}:{actor}:{seq}"),
                stored_not_before,
                delay_seconds,
                now(),
            );
            if effective != stored_not_before {
                rec["not_before_unix"] = json!(effective);
            }
        }
        return Ok(Some(rec));
    }

    match latest {
        Some((invocation, _rowid, failed_work, state)) if state == "provider_failed" => {
            let Some((seq, mut rec)) = scheduled_with_seq(db, &invocation)? else {
                return Ok(None);
            };
            if operator_reset_seq(db, &failed_work, actor)? > seq {
                return Ok(None);
            }
            if let Some(work) = current_work {
                if work != failed_work && operator_reset_seq(db, work, actor)? > seq {
                    return Ok(None);
                }
            }
            if let (Some(stored_not_before), Some(delay_seconds)) = (
                rec["not_before_unix"].as_i64(),
                rec["delay_seconds"].as_i64(),
            ) {
                let effective = clamp_backward_clock_deadline(
                    db,
                    &invocation,
                    stored_not_before,
                    delay_seconds,
                    now(),
                );
                if effective != stored_not_before {
                    rec["not_before_unix"] = json!(effective);
                }
            }
            Ok(Some(rec))
        }
        _ => Ok(None),
    }
}

/// Latest event seq representing an operator intervention for `(work, actor)`:
/// an explicit resume/user message/amendment/acceptance targeting `actor` or `*`
/// in `work`, a non-runtime `control_changed` to `running` targeting `actor`
/// or `*` in `work` (or global `work = ''`), or a newer persona/workspace
/// provider configuration change.
pub(in crate::neural) fn operator_reset_seq(
    db: &Connection,
    work: &str,
    actor: &str,
) -> Result<i64> {
    let mut stmt = db.prepare_cached(
        "SELECT COALESCE(MAX(seq), 0) FROM (
           SELECT COALESCE(MAX(seq), 0) AS seq
           FROM events
           WHERE work = ?1
             AND target = ?2
             AND kind IN ('explicit_resume', 'user_message', 'requirements_amended', 'user_acceptance')
           UNION ALL
           SELECT COALESCE(MAX(seq), 0) AS seq
           FROM events
           WHERE work = ?1
             AND target = '*'
             AND kind IN ('explicit_resume', 'user_message', 'requirements_amended', 'user_acceptance')
           UNION ALL
           SELECT COALESCE(MAX(e.seq), 0) AS seq
           FROM events e
           JOIN objects o ON o.digest = e.digest
           WHERE e.kind = 'control_changed'
             AND e.work IN (?1, '')
             AND e.target IN (?2, '*')
             AND e.actor != 'runtime'
             AND json_valid(CAST(o.bytes AS TEXT))
             AND json_extract(CAST(o.bytes AS TEXT), '$.state') = 'running'
           UNION ALL
           SELECT COALESCE(MAX(seq), 0) AS seq
           FROM events
           WHERE kind = 'configuration_changed'
             AND work IN (?1, '')
             AND target IN (?2, '*')
             AND invocation IS NULL
           UNION ALL
           SELECT COALESCE(MAX(seq), 0) AS seq
           FROM events
           WHERE kind = 'workspace_connection_changed'
             AND invocation IS NULL
         )",
    )?;
    Ok(stmt.query_row(params![work, actor], |row| row.get(0))?)
}

/// If the latest non-probe invocation for `(work, actor)` was rejected with a
/// still-future backoff `not_before_unix` (and no subsequent operator reset
/// event occurred), return `Some(not_before_unix)`.
pub(in crate::neural) fn pending_rejection(
    db: &Connection,
    work: &str,
    actor: &str,
) -> Result<Option<i64>> {
    let latest: Option<(String, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT id, state FROM invocations
             WHERE work=?1 AND actor=?2
               AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
               AND state NOT GLOB 'probe_*'
               AND state NOT IN ('abandoned_preparation', 'canceled_response')
             ORDER BY rowid DESC LIMIT 1",
        )?;
        stmt.query_row(params![work, actor], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
    };
    let Some((invocation, state)) = latest else {
        return Ok(None);
    };
    if state != "rejected" {
        return Ok(None);
    }
    let Some((seq, digest)): Option<(i64, String)> = ({
        let mut stmt = db.prepare_cached(
            "SELECT seq, digest FROM events
             WHERE invocation=?1 AND kind='decision_rejected'
             ORDER BY seq DESC LIMIT 1",
        )?;
        stmt.query_row([&invocation], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
    }) else {
        return Ok(None);
    };
    let body: Value = store::object(db, &digest)?;
    let Some(stored_not_before) = body["not_before_unix"].as_i64() else {
        return Ok(None);
    };
    let delay_seconds = body["delay_seconds"].as_i64().unwrap_or(60).max(0);
    let current = now();
    let not_before =
        clamp_backward_clock_deadline(db, &invocation, stored_not_before, delay_seconds, current);
    if current >= not_before {
        return Ok(None);
    }
    if operator_reset_seq(db, work, actor)? > seq {
        return Ok(None);
    }
    Ok(Some(not_before))
}

/// Called in the transaction that retains the failed attempt. Only an ordinary
/// decision with no complete response qualifies. Authentication, provider refusals,
/// malformed streams, binding errors, cancellation and probes keep their own
/// dispositions. Remote termination and absence of charges are never inferred.
pub fn schedule(
    db: &Connection,
    work: &str,
    actor: &str,
    invocation: &str,
    receipt_reference: &str,
    error: &ProviderError,
    probe: bool,
) -> Result<ScheduleOutcome> {
    let ProviderError::Attempt { failure: kind, receipt } = error else {
        return Ok(ScheduleOutcome::NotEligible);
    };
    if probe || receipt.response_completed {
        return Ok(ScheduleOutcome::NotEligible);
    }
    let is_temporary_overload = receipt.stream_diagnostic.as_ref().is_some_and(|sd| {
        temporary_overload(sd)
            || (is_error_event_diagnostic(sd)
                && receipt
                    .stream_error_diagnostic
                    .as_ref()
                    .is_some_and(temporary_overload_http_error))
    }) && !receipt
        .stream_error_diagnostic
        .as_ref()
        .is_some_and(non_retryable_http_error);
    let transient_terminal_failed = matches!(
        receipt.reported_terminal_status,
        Some(ReportedTerminalStatus::Failed)
    ) && matches!(kind, Failure::RemoteFailure)
        && receipt.http_status == Some(200)
        && is_temporary_overload;
    if receipt.reported_terminal_status.is_some() && !transient_terminal_failed {
        return Ok(ScheduleOutcome::NotEligible);
    }
    let cause = match (kind, receipt.http_status) {
        (
            Failure::Network | Failure::Timeout,
            None | Some(200 | 408 | 429 | 500 | 502..=504 | 520..=526 | 529 | 530),
        ) if !receipt
            .http_diagnostic
            .as_ref()
            .is_some_and(non_retryable_http_error)
            && !receipt
                .stream_error_diagnostic
                .as_ref()
                .is_some_and(non_retryable_http_error) =>
        {
            "network"
        }
        // An upstream proxy/gateway, Colab tunnel, or local LLM server can close an
        // established HTTP 200 SSE stream with a clean TCP FIN before response completion.
        // Treat that premature EOF identically to a mid-stream transport drop
        // (zero response adopted).
        (Failure::Protocol, Some(200))
            if receipt.stream_eof
                && receipt
                    .stream_diagnostic
                    .as_ref()
                    .is_some_and(premature_stream_eof)
                && !receipt
                    .stream_error_diagnostic
                    .as_ref()
                    .is_some_and(non_retryable_http_error) =>
        {
            "network"
        }
        // An established SSE stream can explicitly reject a request because
        // the service is overloaded, rate-limited, or encountering a transient
        // server error (via standalone error or response.failed). Quota,
        // authentication, context-size, and request errors keep their disposition.
        (Failure::RemoteFailure, Some(200)) if is_temporary_overload => "provider_overload",
        // Transient HTTP 429 rate limits before any stream event, excluding
        // quota exhaustion, authentication, permission, and invalid-request errors.
        (Failure::HttpStatus, Some(429))
            if receipt.event_count == 0
                && receipt
                    .http_diagnostic
                    .as_ref()
                    .is_none_or(|d| d.body_complete && !non_retryable_http_error(d)) =>
        {
            "rate_limit"
        }
        // A proxy or upstream can return a non-JSON error page or a structured
        // temporary server/unavailable/overloaded JSON error (including HTTP 408,
        // 529, and Cloudflare 520-526/530 payloads) before any SSE event arrives.
        // Exclude explicit quota, auth, permission, and request errors.
        (Failure::HttpStatus, Some(408 | 500 | 502..=504 | 520..=526 | 529 | 530))
            if receipt.event_count == 0
                && receipt
                    .http_diagnostic
                    .as_ref()
                    .is_none_or(|d| !d.body_complete || !non_retryable_http_error(d)) =>
        {
            "gateway_http"
        }
        _ => return Ok(ScheduleOutcome::NotEligible),
    };
    let digest = receipt_reference
        .strip_prefix("object:")
        .ok_or_else(|| failure("Expected exact failed receipt"))?;
    let untouched: bool = {
        let mut stmt = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE id=?1 AND work=?2 AND actor=?3 AND receipt=?4 AND state='provider_failed' AND response IS NULL)
              AND NOT EXISTS(SELECT 1 FROM versions WHERE invocation=?1)
              AND NOT EXISTS(SELECT 1 FROM outbox WHERE invocation=?1)",
        )?;
        stmt.query_row(params![invocation, work, actor, digest], |row| row.get(0))?
    };
    if !untouched || receipt.audit.invocation_id != invocation {
        return Err(failure(
            "inference recovery requires a failed attempt with no adopted state or effects",
        ));
    }
    let previous_inv: Option<(String, i64, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT id, rowid, work FROM invocations
             WHERE actor=?1
               AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
               AND state NOT GLOB 'probe_*'
               AND state NOT IN ('abandoned_preparation', 'canceled_response')
               AND rowid<(SELECT rowid FROM invocations WHERE id=?2)
             ORDER BY rowid DESC LIMIT 1",
        )?;
        stmt.query_row(params![actor, invocation], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?
    };
    let cutoff_rowid = previous_inv.as_ref().map_or(0_i64, |(_, rowid, _)| *rowid);
    let previous = if let Some((_, _, rec)) =
        latest_standalone_pre_prepare_recovery(db, Some(work), actor, cutoff_rowid)?
    {
        Some(rec)
    } else {
        match previous_inv {
            Some((prev_id, _prev_rowid, prev_work)) => match scheduled_with_seq(db, &prev_id)? {
                Some((prev_seq, value)) => {
                    if operator_reset_seq(db, &prev_work, actor)? > prev_seq
                        || (prev_work != work && operator_reset_seq(db, work, actor)? > prev_seq)
                    {
                        None
                    } else {
                        Some(value)
                    }
                }
                None => None,
            },
            None => None,
        }
    };
    let failures = previous
        .as_ref()
        .map(|value| {
            value["consecutive_failures"]
                .as_u64()
                .ok_or_else(|| failure("invalid retained inference recovery count"))
        })
        .transpose()?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| failure("inference recovery count overflow"))?;
    if failures > MAX_CONSECUTIVE_RECOVERY_ATTEMPTS {
        return Ok(ScheduleOutcome::Exhausted {
            consecutive_failures: failures,
            max_attempts: MAX_CONSECUTIVE_RECOVERY_ATTEMPTS,
            cause,
        });
    }
    // Space attempts during sustained outages without hammering storage or
    // providers; the interval saturates at 300s and caps at
    // MAX_CONSECUTIVE_RECOVERY_ATTEMPTS before pausing for operator attention.
    // Scheduling remains subject to all controls and explicit stops.
    const BACKOFF_SECONDS: &[i64] = &[5, 10, 20, 40, 60, 120, 300];
    let idx = usize::try_from(failures - 1)
        .unwrap_or(BACKOFF_SECONDS.len() - 1)
        .min(BACKOFF_SECONDS.len() - 1);
    let current_unix = now();
    let server_retry_after = receipt
        .rate_limit
        .as_ref()
        .and_then(|rl| rate_limit_retry_after_seconds(rl, current_unix));
    let base_delay = BACKOFF_SECONDS[idx].max(server_retry_after.unwrap_or(0));
    let delay_seconds = apply_deterministic_jitter(base_delay, actor, invocation, failures);
    let not_before_unix = current_unix
        .checked_add(delay_seconds)
        .ok_or_else(|| failure("inference recovery time overflow"))?;
    store::event(db, work, "runtime", actor, "inference_recovery_scheduled", &json!({
        "failed_invocation":invocation,
        "failed_receipt":receipt_reference,
        "cause":cause,"http_status":receipt.http_status,
        "consecutive_failures":failures,
        "max_consecutive_failures":MAX_CONSECUTIVE_RECOVERY_ATTEMPTS,
        "delay_seconds":delay_seconds,
        "not_before_unix":not_before_unix,
        "fresh_inference":true,
        "prior_response_adopted":false,
        "external_operations_replayed":false,
        "remote_stop_confirmed":receipt.remote_stop_confirmed,
        "remote_effects_and_charges_may_remain":receipt.remote_effects_and_charges_may_remain,
        "meaning":"A transport or temporary service failure left no complete decision and adopted no state or operations. Fresh inference may be scheduled after this time using current state and selected context. All controls, explicit stops and current authority still apply. This does not establish remote termination or zero charges."
    }), Some(invocation))?;
    Ok(ScheduleOutcome::Scheduled)
}
