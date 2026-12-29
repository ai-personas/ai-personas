//! Fresh inference after an observed transport or temporary service failure. This never retries an
//! external operation or adopts an incomplete provider response.
use super::{failure, now, store, Result};
use crate::provider::{Failure, ProviderError, ReportedTerminalStatus};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

/// Cap automatic fresh-inference retries during sustained provider outages.
/// Across BACKOFF_SECONDS (&[5, 10, 20, 40, 60, 120, 300]), 12 consecutive
/// recovery attempts span ~35-40 minutes before pausing for operator attention.
pub const MAX_CONSECUTIVE_RECOVERY_ATTEMPTS: u64 = 12;

/// Cap pure local ACP pacing/spacing waits (which do not pollute `consecutive_failures`).
const MAX_CONSECUTIVE_LOCAL_ACP_PACING_ATTEMPTS: u64 = 64;

const BACKWARD_DEADLINE_MAX_ENTRIES: usize = 1024;
const BACKWARD_DEADLINE_MAX_MONO_WAIT_SECS: u64 = 86_400 * 365 * 10;
const BACKWARD_DEADLINE_EXPIRED_GRACE: Duration = Duration::from_secs(60);

type BackwardDeadlineKey = (String, String, i64);
type BackwardDeadlineMap = BTreeMap<BackwardDeadlineKey, Instant>;

static BACKWARD_DEADLINES: OnceLock<Mutex<BackwardDeadlineMap>> = OnceLock::new();
static ACTIVE_BACKWARD_DEADLINES: AtomicUsize = AtomicUsize::new(0);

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
        && !matches!(
            d.remote_error_type,
            Some("insufficient_quota" | "billing_error")
        )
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

fn diagnostic_has_rate_limit_context(
    d: &crate::provider::HttpErrorDiagnostic,
    http_status: Option<u16>,
) -> bool {
    http_status == Some(429)
        || d.error_type == Some("rate_limit_error")
        || d.error_code == Some("rate_limit_exceeded")
        || d.message
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains("resource_exhausted"))
}

pub(in crate::neural) fn is_hard_quota_message(msg: &str, rate_limited_context: bool) -> bool {
    crate::provider::HttpErrorDiagnostic::is_hard_quota_message(msg, rate_limited_context)
}

fn is_hard_quota_diagnostic_with_status(
    d: &crate::provider::HttpErrorDiagnostic,
    http_status: Option<u16>,
) -> bool {
    let rate_limited_context = diagnostic_has_rate_limit_context(d, http_status);
    matches!(d.error_type, Some("insufficient_quota" | "billing_error"))
        || matches!(d.error_code, Some("insufficient_quota"))
        || d.message
            .as_deref()
            .is_some_and(|m| is_hard_quota_message(m, rate_limited_context))
}

#[cfg(test)]
pub(in crate::neural) fn is_hard_quota_diagnostic(
    d: &crate::provider::HttpErrorDiagnostic,
) -> bool {
    is_hard_quota_diagnostic_with_status(d, None)
}

pub(in crate::neural) fn is_hard_quota_provider_error(error: &ProviderError) -> bool {
    let ProviderError::Attempt { receipt, .. } = error else {
        return false;
    };
    if receipt.http_status == Some(402) {
        return true;
    }
    if receipt
        .http_diagnostic
        .as_ref()
        .is_some_and(|d| is_hard_quota_diagnostic_with_status(d, receipt.http_status))
    {
        return true;
    }
    let stream_rate_limited_status = receipt.stream_diagnostic.as_ref().and_then(|sd| {
        (sd.remote_error_type == Some("rate_limit_error")
            || sd.remote_error_code == Some("rate_limit_exceeded"))
        .then_some(429)
    });
    if receipt.stream_error_diagnostic.as_ref().is_some_and(|d| {
        is_hard_quota_diagnostic_with_status(d, stream_rate_limited_status.or(receipt.http_status))
    }) {
        return true;
    }
    receipt.stream_diagnostic.as_ref().is_some_and(|sd| {
        sd.remote_error_code == Some("insufficient_quota")
            || matches!(
                sd.remote_error_type,
                Some("insufficient_quota" | "billing_error")
            )
    })
}

fn non_retryable_http_error_with_status(
    d: &crate::provider::HttpErrorDiagnostic,
    http_status: Option<u16>,
) -> bool {
    // Rely primarily on canonical `error_type` / `error_code` normalized by
    // `provider::http_error`, keeping un-normalized hard-quota signals as backup.
    is_hard_quota_diagnostic_with_status(d, http_status)
        || matches!(
            d.error_type,
            Some(
                "authentication_error"
                    | "permission_error"
                    | "invalid_request_error"
                    | "request_too_large"
                    | "not_found_error"
                    | "exceed_context_size_error"
            )
        )
        || matches!(
            d.error_code,
            Some(
                "invalid_api_key"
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

#[cfg(test)]
fn non_retryable_http_error(d: &crate::provider::HttpErrorDiagnostic) -> bool {
    non_retryable_http_error_with_status(d, None)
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

fn diagnostic_retry_delay_seconds(
    d: &crate::provider::HttpErrorDiagnostic,
    current_unix: i64,
) -> Option<i64> {
    let current_u64 = u64::try_from(current_unix.max(0)).unwrap_or(0);
    let raw_secs: Option<u64> = d
        .resets_at_unix
        .filter(|&ts| ts > current_u64)
        .map(|ts| ts.saturating_sub(current_u64))
        .or_else(|| d.resets_in_seconds.filter(|&s| s > 0))
        .or_else(|| d.retry_delay_secs.filter(|&s| s > 0))
        .or_else(|| {
            d.retry_after_ms
                .filter(|&ms| ms > 0)
                .map(|ms| ms.saturating_add(999) / 1000)
        });
    raw_secs.map(|s| i64::try_from(s).unwrap_or(86_400).clamp(1, 86_400))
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

fn acp_exact_retry_unix(receipt: &crate::provider::AttemptReceipt) -> Option<i64> {
    let progress = receipt.stream_progress.as_ref()?;
    if progress.get("wire").and_then(Value::as_str) != Some("acp_stdio") {
        return None;
    }
    let ts = progress
        .get("earliest_retry_unix")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        })?;
    (ts > 0).then_some(ts)
}

pub(in crate::neural) fn deterministic_persona_stagger_secs(
    actor: &str,
    invocation: &str,
    failures: u64,
    max_stagger_secs: i64,
) -> i64 {
    if max_stagger_secs <= 1 {
        return max_stagger_secs.max(1);
    }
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
    let span = u64::try_from(max_stagger_secs).unwrap_or(1).max(1);
    1 + i64::try_from(hash % span).unwrap_or(0)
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
    clamp_backward_clock_deadline_at(
        db,
        invocation_key,
        stored_not_before,
        delay_seconds,
        current_unix,
        Instant::now(),
    )
}

fn clamp_backward_clock_deadline_at(
    db: &Connection,
    invocation_key: &str,
    stored_not_before: i64,
    delay_seconds: i64,
    current_unix: i64,
    now_mono: Instant,
) -> i64 {
    let max_wait = delay_seconds.max(0);
    if stored_not_before.saturating_sub(current_unix) <= max_wait
        && ACTIVE_BACKWARD_DEADLINES.load(Ordering::Acquire) == 0
    {
        return stored_not_before;
    }
    let db_id = db
        .path()
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            // SAFETY: `db.handle()` returns the underlying sqlite3 handle pointer for this
            // live `&Connection`; we only format its address as a stable key so moving
            // `Store` across threads does not invalidate in-memory DB entries.
            format!("mem:{:p}", unsafe { db.handle() })
        });
    let mut map = BACKWARD_DEADLINES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // Lazily prune entries that are wall-clock expired for this DB or past the
    // monotonic expiry grace window so stale entries never grow unbounded.
    map.retain(|(entry_db, _, entry_not_before), d| {
        let wall_expired = *entry_db == db_id && *entry_not_before <= current_unix;
        let mono_stale = now_mono.saturating_duration_since(*d) >= BACKWARD_DEADLINE_EXPIRED_GRACE;
        !wall_expired && !mono_stale
    });
    let key = (db_id, invocation_key.to_owned(), stored_not_before);
    let deadline = if let Some(&existing) = map.get(&key) {
        existing
    } else if stored_not_before.saturating_sub(current_unix) > max_wait {
        while map.len() >= BACKWARD_DEADLINE_MAX_ENTRIES {
            if let Some(oldest) = map.iter().min_by_key(|(_, &d)| d).map(|(k, _)| k.clone()) {
                map.remove(&oldest);
            } else {
                break;
            }
        }
        let d = now_mono
            .checked_add(Duration::from_secs(
                u64::try_from(max_wait)
                    .unwrap_or(0)
                    .min(BACKWARD_DEADLINE_MAX_MONO_WAIT_SECS),
            ))
            .unwrap_or(now_mono);
        map.insert(key, d);
        d
    } else {
        ACTIVE_BACKWARD_DEADLINES.store(map.len(), Ordering::Release);
        return stored_not_before;
    };
    ACTIVE_BACKWARD_DEADLINES.store(map.len(), Ordering::Release);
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
/// provider configuration change (excluding automatic `runtime_elastic_router`
/// rebinds so proactive elastic routing never resets rejection/recovery limits).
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
             AND actor != 'runtime_elastic_router'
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
    let stream_rate_limited_status = receipt.stream_diagnostic.as_ref().and_then(|sd| {
        (sd.remote_error_type == Some("rate_limit_error")
            || sd.remote_error_code == Some("rate_limit_exceeded"))
        .then_some(429)
    });
    let stream_http_status = stream_rate_limited_status.or(receipt.http_status);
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
        .is_some_and(|d| non_retryable_http_error_with_status(d, stream_http_status));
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
            .is_some_and(|d| non_retryable_http_error_with_status(d, receipt.http_status))
            && !receipt
                .stream_error_diagnostic
                .as_ref()
                .is_some_and(|d| non_retryable_http_error_with_status(d, stream_http_status)) =>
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
                    .is_some_and(|d| non_retryable_http_error_with_status(d, stream_http_status)) =>
        {
            "network"
        }
        // An established SSE stream can explicitly reject a request because
        // the service is overloaded, rate-limited, or encountering a transient
        // server error (via standalone error or response.failed). Quota,
        // authentication, context-size, and request errors keep their disposition.
        (Failure::RemoteFailure, Some(200)) if is_temporary_overload => "provider_overload",
        // Transient HTTP 429 rate limits before any stream event (or synthetic
        // acp_stdio cooling/pacing 429s that preserve streamed event counts),
        // excluding quota exhaustion, authentication, permission, and invalid-request errors.
        (Failure::HttpStatus, Some(429))
            if (receipt.event_count == 0
                || (receipt
                    .stream_progress
                    .as_ref()
                    .and_then(|sp| sp.get("wire"))
                    .and_then(Value::as_str)
                    == Some("acp_stdio")
                    && !receipt.response_completed))
                && receipt.http_diagnostic.as_ref().is_none_or(|d| {
                    d.body_complete && !non_retryable_http_error_with_status(d, Some(429))
                }) =>
        {
            "rate_limit"
        }
        // A proxy or upstream can return a non-JSON error page or a structured
        // temporary server/unavailable/overloaded JSON error (including HTTP 408,
        // 529, and Cloudflare 520-526/530 payloads) before any SSE event arrives,
        // or acp_stdio can return a synthetic HTTP 503 for non-JSON/empty output
        // while preserving observed stream event counts.
        // Exclude explicit quota, auth, permission, and request errors.
        (Failure::HttpStatus, Some(408 | 500 | 502..=504 | 520..=526 | 529 | 530))
            if (receipt.event_count == 0
                || (receipt
                    .stream_progress
                    .as_ref()
                    .and_then(|sp| sp.get("wire"))
                    .and_then(Value::as_str)
                    == Some("acp_stdio")
                    && !receipt.response_completed))
                && receipt.http_diagnostic.as_ref().is_none_or(|d| {
                    !d.body_complete
                        || !non_retryable_http_error_with_status(d, receipt.http_status)
                }) =>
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
    let prev_consecutive_failures = previous
        .as_ref()
        .map(|value| {
            value["consecutive_failures"]
                .as_u64()
                .ok_or_else(|| failure("invalid retained inference recovery count"))
        })
        .transpose()?
        .unwrap_or(0);
    let prev_local_acp_pacing_attempts = previous
        .as_ref()
        .and_then(|value| value["local_acp_pacing_attempts"].as_u64())
        .unwrap_or(0);
    let is_pure_local_acp_pacing = matches!(
        crate::provider::acp::classify_local_acp_pacing_backoff(
            receipt.http_status,
            receipt.stream_progress.as_ref(),
        ),
        crate::provider::acp::SyntheticAcp429BackoffDisposition::SuppressFriction
    );
    let (failures, local_acp_pacing_attempts, max_attempts) = if is_pure_local_acp_pacing {
        let pacing_attempts = prev_local_acp_pacing_attempts
            .checked_add(1)
            .ok_or_else(|| failure("local ACP pacing attempt count overflow"))?;
        if pacing_attempts > MAX_CONSECUTIVE_LOCAL_ACP_PACING_ATTEMPTS {
            return Ok(ScheduleOutcome::Exhausted {
                consecutive_failures: pacing_attempts,
                max_attempts: MAX_CONSECUTIVE_LOCAL_ACP_PACING_ATTEMPTS,
                cause,
            });
        }
        (
            prev_consecutive_failures,
            pacing_attempts,
            MAX_CONSECUTIVE_LOCAL_ACP_PACING_ATTEMPTS,
        )
    } else {
        let next_failures = prev_consecutive_failures
            .checked_add(1)
            .ok_or_else(|| failure("inference recovery count overflow"))?;
        if next_failures > MAX_CONSECUTIVE_RECOVERY_ATTEMPTS {
            return Ok(ScheduleOutcome::Exhausted {
                consecutive_failures: next_failures,
                max_attempts: MAX_CONSECUTIVE_RECOVERY_ATTEMPTS,
                cause,
            });
        }
        (next_failures, 0, MAX_CONSECUTIVE_RECOVERY_ATTEMPTS)
    };
    let jitter_attempt = if is_pure_local_acp_pacing {
        local_acp_pacing_attempts
    } else {
        failures
    };
    // Space attempts during sustained outages without hammering storage or
    // providers; the interval saturates at 300s and caps at `max_attempts`
    // before pausing for operator attention. When ACP supplies an exact
    // `earliest_retry_unix`, wake right after that rollover with bounded
    // per-persona stagger instead of a generic exponential delay or 3600s cap.
    // Scheduling remains subject to all controls and explicit stops.
    const BACKOFF_SECONDS: &[i64] = &[5, 10, 20, 40, 60, 120, 300];
    let idx = usize::try_from(failures.saturating_sub(1))
        .unwrap_or(BACKOFF_SECONDS.len() - 1)
        .min(BACKOFF_SECONDS.len() - 1);
    let current_unix = now();
    let (delay_seconds, acp_exact_meta) = if let Some(target_unix) = acp_exact_retry_unix(receipt) {
        let exact_wait = target_unix.saturating_sub(current_unix).clamp(1, 86_400);
        let base_wait = if is_pure_local_acp_pacing || target_unix > current_unix {
            exact_wait
        } else {
            BACKOFF_SECONDS[idx]
        };
        let max_stagger = if base_wait < 30 { 15 } else { 30 };
        let stagger =
            deterministic_persona_stagger_secs(actor, invocation, jitter_attempt, max_stagger);
        (
            base_wait.saturating_add(stagger),
            Some((target_unix, stagger)),
        )
    } else {
        let header_retry_after = receipt
            .rate_limit
            .as_ref()
            .and_then(|rl| rate_limit_retry_after_seconds(rl, current_unix));
        let body_retry_after = receipt
            .http_diagnostic
            .as_ref()
            .and_then(|d| diagnostic_retry_delay_seconds(d, current_unix))
            .or_else(|| {
                receipt
                    .stream_error_diagnostic
                    .as_ref()
                    .and_then(|d| diagnostic_retry_delay_seconds(d, current_unix))
            });
        let server_retry_after = match (header_retry_after, body_retry_after) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let base_delay = BACKOFF_SECONDS[idx].max(server_retry_after.unwrap_or(0));
        (
            apply_deterministic_jitter(base_delay, actor, invocation, jitter_attempt),
            None,
        )
    };
    let not_before_unix = current_unix
        .checked_add(delay_seconds)
        .ok_or_else(|| failure("inference recovery time overflow"))?;
    let mut payload = json!({
        "failed_invocation": invocation,
        "failed_receipt": receipt_reference,
        "cause": cause,
        "http_status": receipt.http_status,
        "consecutive_failures": failures,
        "max_consecutive_failures": max_attempts,
        "delay_seconds": delay_seconds,
        "not_before_unix": not_before_unix,
        "fresh_inference": true,
        "prior_response_adopted": false,
        "external_operations_replayed": false,
        "remote_stop_confirmed": receipt.remote_stop_confirmed,
        "remote_effects_and_charges_may_remain": receipt.remote_effects_and_charges_may_remain,
        "meaning": "A transport or temporary service failure left no complete decision and adopted no state or operations. Fresh inference may be scheduled after this time using current state and selected context. All controls, explicit stops and current authority still apply. This does not establish remote termination or zero charges."
    });
    if let (true, Some(obj)) = (is_pure_local_acp_pacing, payload.as_object_mut()) {
        obj.insert(
            "local_acp_pacing_attempts".to_owned(),
            json!(local_acp_pacing_attempts),
        );
    }
    if let (Some((target_unix, stagger)), Some(obj)) = (acp_exact_meta, payload.as_object_mut()) {
        obj.insert("earliest_retry_unix".to_owned(), json!(target_unix));
        obj.insert("stagger_seconds".to_owned(), json!(stagger));
        obj.insert(
            "local_acp_pacing".to_owned(),
            json!(is_pure_local_acp_pacing),
        );
    }
    store::event(
        db,
        work,
        "runtime",
        actor,
        "inference_recovery_scheduled",
        &payload,
        Some(invocation),
    )?;
    Ok(ScheduleOutcome::Scheduled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_diag(
        error_type: Option<&'static str>,
        error_code: Option<&'static str>,
        message: Option<&str>,
    ) -> crate::provider::HttpErrorDiagnostic {
        crate::provider::HttpErrorDiagnostic {
            body_bytes_observed: 128,
            body_sha256: "0".repeat(64),
            body_complete: true,
            json_observed: true,
            error_type,
            error_code,
            unsupported_parameter: None,
            message: message.map(str::to_owned),
            message_redacted: false,
            resets_at_unix: None,
            resets_in_seconds: None,
            retry_after_ms: None,
            retry_delay_secs: None,
        }
    }

    #[test]
    fn non_retryable_http_error_catches_hard_quota_exhaustion_messages() {
        let hard_quota_messages = [
            "The usage limit has been reached. Please try again later.",
            "You've hit your usage limit for gpt-5.4.",
            "Error code: usage_limit_reached",
            "You exceeded your current quota, please check your plan and billing details.",
            "Quota exceeded for metric: limit: 0",
            "Your credit balance is too low to access the Anthropic API.",
            "Billing hard limit has been reached.",
            "Rate limit exceeded: free-models-per-day.",
            "Insufficient credits to complete request.",
            "compute_units_exhausted on Colab runtime",
        ];
        for msg in hard_quota_messages {
            let d = http_diag(Some("rate_limit_error"), None, Some(msg));
            assert!(
                non_retryable_http_error(&d),
                "expected non_retryable_http_error=true for message: {msg}"
            );
            assert!(
                is_hard_quota_diagnostic(&d),
                "expected is_hard_quota_diagnostic=true for message: {msg}"
            );
        }

        // Ordinary transient RPM/TPM 429 rate limits must remain retryable.
        let transient_429 = http_diag(
            Some("rate_limit_error"),
            Some("rate_limit_exceeded"),
            Some("Rate limit reached for requests per min (RPM). Please try again in 2s."),
        );
        assert!(
            !non_retryable_http_error(&transient_429),
            "transient 429 RPM rate limit must remain retryable"
        );
        assert!(!is_hard_quota_diagnostic(&transient_429));
    }

    #[test]
    fn recovery_gates_limit_zero_and_aligns_hard_quota_phrases() {
        // HTTP 400 validation containing "limit: 0" must NOT be classified as hard quota.
        let http_400_validation = http_diag(
            Some("invalid_request_error"),
            None,
            Some("limit: 0 is invalid"),
        );
        assert!(!is_hard_quota_diagnostic(&http_400_validation));
        assert!(!is_hard_quota_diagnostic_with_status(
            &http_400_validation,
            Some(400)
        ));

        let untyped_400 = http_diag(None, None, Some("limit: 0 is invalid"));
        assert!(!is_hard_quota_diagnostic_with_status(
            &untyped_400,
            Some(400)
        ));

        // Non-zero limits like "limit: 05" and "limit: 0.5" must NOT be classified as hard quota.
        for msg in [
            "Rate limit reached: limit: 05 per minute",
            "Rate limit reached: limit: 0.5 req/s",
        ] {
            let d = http_diag(Some("rate_limit_error"), Some("rate_limit_exceeded"), Some(msg));
            assert!(!is_hard_quota_diagnostic(&d), "msg={msg}");
            assert!(!non_retryable_http_error(&d), "msg={msg}");
        }

        // HTTP 429 / RESOURCE_EXHAUSTED with "limit: 0" IS hard quota.
        let untyped_429 = http_diag(None, None, Some("Quota exceeded, limit: 0"));
        assert!(is_hard_quota_diagnostic_with_status(
            &untyped_429,
            Some(429)
        ));
        assert!(non_retryable_http_error_with_status(
            &untyped_429,
            Some(429)
        ));

        let resource_exhausted = http_diag(None, None, Some("RESOURCE_EXHAUSTED: metric limit: 0"));
        assert!(is_hard_quota_diagnostic(&resource_exhausted));

        // Anthropic HTTP 400 credit balance + aligned phrases from error_classify match unconditionally.
        for msg in [
            "Your credit balance is too low to access the Anthropic API.",
            "Organization spending limit reached.",
            "Daily free limit reached.",
        ] {
            let d = http_diag(Some("invalid_request_error"), None, Some(msg));
            assert!(is_hard_quota_diagnostic(&d), "msg={msg}");
        }
    }

    fn test_acp_429_error(
        invocation_id: &str,
        retry_after_seconds: Option<u64>,
        progress: Option<Value>,
    ) -> ProviderError {
        let audit = crate::provider::RequestAudit {
            invocation_id: invocation_id.to_owned(),
            prompt_sha256: "0".repeat(64),
            prompt_bytes: 128,
            reusable_prefix_bytes: None,
            stable_user_prefix_bytes: None,
            user_checkpoint_boundaries: Vec::new(),
            prompt_cache_key: None,
            preferred_slot_id: None,
            input_history: None,
            schema_sha256: "1".repeat(64),
            schema_bytes: 64,
            instructions_sha256: "2".repeat(64),
            request_sha256: "3".repeat(64),
            request_bytes: 256,
            configuration_sha256: "4".repeat(64),
            transport_profile: crate::provider::AccessMode::Acp.profile().to_owned(),
            max_output_tokens: None,
            temperature: None,
            presence_penalty: None,
            wire_reasoning_effort: None,
            enable_thinking: None,
            server_reasoning_budget: None,
            account_sha256: None,
            image_inputs: Vec::new(),
        };
        let receipt = crate::provider::AttemptReceipt {
            audit,
            intake_expires_at_unix: None,
            intake_prelaunch_checked_at_unix: None,
            dispatch_may_have_begun: false,
            http_status: Some(429),
            http_diagnostic: None,
            rate_limit: retry_after_seconds.map(|secs| crate::provider::RateLimitDiagnostic {
                retry_after_seconds: Some(secs),
                ..Default::default()
            }),
            network_diagnostic: None,
            stream_bytes_observed: 0,
            stream_eof: false,
            event_count: 0,
            response_completed: false,
            reported_terminal_status: None,
            stream_diagnostic: None,
            stream_error_diagnostic: None,
            stream_progress: progress,
            response_id: None,
            response_id_sha256: None,
            private_output_items: None,
            web_search: None,
            reported_effort: None,
            previous_reported_effort: None,
            requested_model: Some("default".to_owned()),
            reported_model: None,
            usage: crate::provider::Usage::default(),
            elapsed_ms: 50,
            remote_stop_confirmed: false,
            remote_effects_and_charges_may_remain: false,
            colab_runtime: None,
            observed_id_slot: None,
        };
        ProviderError::Attempt {
            failure: Failure::HttpStatus,
            receipt: Box::new(receipt),
        }
    }

    fn insert_failed_invocation(db: &Connection, actor: &str, inv_id: &str) -> String {
        let snap_digest = store::put(db, &json!({"work": "w1", "inv": inv_id})).expect("snap");
        let rcpt_digest = store::put(db, &json!({"receipt_for": inv_id})).expect("rcpt");
        let ts = now();
        db.execute(
            "INSERT INTO invocations(id, work, actor, state, snapshot, receipt, created, updated)
             VALUES(?1, 'w1', ?2, 'provider_failed', ?3, ?4, ?5, ?5)",
            params![inv_id, actor, snap_digest, rcpt_digest, ts],
        )
        .expect("insert failed invocation");
        format!("object:{rcpt_digest}")
    }

    #[test]
    fn schedule_honors_exact_acp_earliest_retry_unix_with_bounded_persona_stagger() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        // 1. Exact earliest_retry_unix = now + 1800 wakes in [now + 1801, now + 1830],
        //    and 10 actors stagger across distinct offsets without stampede.
        let base_now = now();
        let target_1800 = base_now + 1800;
        let mut offsets = std::collections::BTreeSet::new();
        for idx in 0..10 {
            let actor = format!("persona-{idx}");
            let inv = format!("inv-stagger-{idx}");
            let rcpt_ref = insert_failed_invocation(db, &actor, &inv);
            let err = test_acp_429_error(
                &inv,
                Some(1800),
                Some(json!({
                    "wire": "acp_stdio",
                    "earliest_retry_unix": target_1800,
                    "excluded": [
                        { "agent": "opencode", "reason": "velocity_capped", "window": "hour", "retry_after_unix": target_1800 }
                    ]
                })),
            );
            let outcome = schedule(db, "w1", &actor, &inv, &rcpt_ref, &err, false).expect("schedule");
            assert_eq!(outcome, ScheduleOutcome::Scheduled);
            let rec = scheduled(db, &inv).expect("scheduled").expect("event");
            let not_before = rec["not_before_unix"].as_i64().expect("not_before_unix");
            let stagger = rec["stagger_seconds"].as_i64().expect("stagger_seconds");
            assert_eq!(rec["earliest_retry_unix"].as_i64(), Some(target_1800));
            assert_eq!(rec["local_acp_pacing"].as_bool(), Some(true));
            assert!(
                (1..=30).contains(&stagger),
                "stagger out of 1..=30 for {actor}: {stagger}"
            );
            assert!(
                not_before > target_1800 && not_before <= target_1800 + 30,
                "not_before={not_before} outside [target+1, target+30] for {actor}"
            );
            offsets.insert(not_before - target_1800);
        }
        assert!(
            offsets.len() >= 5,
            "10 actors must stagger across distinct offsets to avoid stampede, got {offsets:?}"
        );

        // 2. Failure #8 with earliest_retry_unix = now + 12 (local ACP pacing) wakes in
        //    [now + 13, now + 27], NOT 300s exponential saturation, and 15 pure local ACP
        //    pacing retries all stay Scheduled (max_attempts = 64).
        let pacing_actor = "pacing-persona";
        for attempt in 1..=15u64 {
            let inv = format!("inv-pacing-{attempt}");
            let rcpt_ref = insert_failed_invocation(db, pacing_actor, &inv);
            let call_now = now();
            let target_short = call_now + 12;
            let err = test_acp_429_error(
                &inv,
                Some(12),
                Some(json!({
                    "wire": "acp_stdio",
                    "earliest_retry_unix": target_short,
                    "excluded": [
                        { "agent": "opencode", "reason": "velocity_capped", "window": "minute", "retry_after_unix": target_short }
                    ]
                })),
            );
            let outcome =
                schedule(db, "w1", pacing_actor, &inv, &rcpt_ref, &err, false).expect("schedule");
            assert_eq!(
                outcome,
                ScheduleOutcome::Scheduled,
                "pure local ACP pacing attempt #{attempt} must remain Scheduled"
            );
            let rec = scheduled(db, &inv).expect("scheduled").expect("event");
            assert_eq!(rec["consecutive_failures"].as_u64(), Some(0));
            assert_eq!(rec["local_acp_pacing_attempts"].as_u64(), Some(attempt));
            assert_eq!(rec["max_consecutive_failures"].as_u64(), Some(64));
            if attempt == 8 {
                let not_before = rec["not_before_unix"].as_i64().expect("not_before_unix");
                let delay = rec["delay_seconds"].as_i64().expect("delay_seconds");
                let stagger = rec["stagger_seconds"].as_i64().expect("stagger_seconds");
                assert!(
                    (1..=15).contains(&stagger),
                    "short wait stagger must be in 1..=15, got {stagger}"
                );
                assert!(
                    not_before >= call_now + 13 && not_before <= call_now + 27,
                    "failure #8 must wake in [now+13, now+27], got not_before={not_before}, call_now={call_now}"
                );
                assert!(
                    delay <= 27,
                    "failure #8 must not fall back to 300s backoff, got delay={delay}"
                );
            }
        }

        // 3. Daily cap rollover at now + 14_400 is NOT truncated to 3600s even if
        //    RateLimitDiagnostic::retry_after_seconds was clamped to 3600.
        let daily_actor = "daily-cap-persona";
        let daily_inv = "inv-daily-1";
        let daily_rcpt = insert_failed_invocation(db, daily_actor, daily_inv);
        let daily_now = now();
        let target_daily = daily_now + 14_400;
        let daily_err = test_acp_429_error(
            daily_inv,
            Some(3600),
            Some(json!({
                "wire": "acp_stdio",
                "earliest_retry_unix": target_daily,
                "excluded": [
                    { "agent": "opencode", "reason": "cooling_or_unroutable", "retry_after_unix": target_daily }
                ]
            })),
        );
        assert_eq!(
            schedule(db, "w1", daily_actor, daily_inv, &daily_rcpt, &daily_err, false)
                .expect("daily schedule"),
            ScheduleOutcome::Scheduled
        );
        let daily_rec = scheduled(db, daily_inv).expect("scheduled").expect("event");
        let daily_not_before = daily_rec["not_before_unix"]
            .as_i64()
            .expect("daily not_before_unix");
        let daily_delay = daily_rec["delay_seconds"]
            .as_i64()
            .expect("daily delay_seconds");
        assert!(
            daily_not_before > target_daily && daily_not_before <= target_daily + 30,
            "daily rollover must not be truncated to 3600s: not_before={daily_not_before}, target={target_daily}"
        );
        assert!(
            daily_delay >= 14_350,
            "daily delay must not be truncated to 3600s, got {daily_delay}"
        );
        assert_eq!(daily_rec["local_acp_pacing"].as_bool(), Some(false));

        // 4. Genuine upstream 429 still exhausts after MAX_CONSECUTIVE_RECOVERY_ATTEMPTS (12).
        let upstream_actor = "upstream-429-persona";
        for attempt in 1..=13u64 {
            let inv = format!("inv-upstream-{attempt}");
            let rcpt_ref = insert_failed_invocation(db, upstream_actor, &inv);
            let err = test_acp_429_error(
                &inv,
                Some(30),
                Some(json!({
                    "wire": "acp_stdio",
                    "attempts": [
                        { "agent": "gemini_cli", "status": "rate_limited", "http_status": 429 }
                    ]
                })),
            );
            let outcome =
                schedule(db, "w1", upstream_actor, &inv, &rcpt_ref, &err, false).expect("schedule");
            if attempt <= MAX_CONSECUTIVE_RECOVERY_ATTEMPTS {
                assert_eq!(outcome, ScheduleOutcome::Scheduled);
            } else {
                assert_eq!(
                    outcome,
                    ScheduleOutcome::Exhausted {
                        consecutive_failures: 13,
                        max_attempts: MAX_CONSECUTIVE_RECOVERY_ATTEMPTS,
                        cause: "rate_limit",
                    }
                );
            }
        }
    }

    #[test]
    fn schedule_honors_body_retry_delay_secs_and_stream_billing_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;

        let make_direct_wire_429 = |inv_id: &str,
                                    retry_after_header: Option<u64>,
                                    body_retry_delay_secs: Option<u64>|
         -> ProviderError {
            let mut d = http_diag(
                Some("rate_limit_error"),
                Some("rate_limit_exceeded"),
                Some("Rate limit exceeded; please retry after delay."),
            );
            d.retry_delay_secs = body_retry_delay_secs;
            let audit = crate::provider::RequestAudit {
                invocation_id: inv_id.to_owned(),
                prompt_sha256: "0".repeat(64),
                prompt_bytes: 128,
                reusable_prefix_bytes: None,
                stable_user_prefix_bytes: None,
                user_checkpoint_boundaries: Vec::new(),
                prompt_cache_key: None,
                preferred_slot_id: None,
                input_history: None,
                schema_sha256: "1".repeat(64),
                schema_bytes: 64,
                instructions_sha256: "2".repeat(64),
                request_sha256: "3".repeat(64),
                request_bytes: 256,
                configuration_sha256: "4".repeat(64),
                transport_profile: crate::provider::AccessMode::GeminiApiKey.profile().to_owned(),
                max_output_tokens: None,
                temperature: None,
                presence_penalty: None,
                wire_reasoning_effort: None,
                enable_thinking: None,
                server_reasoning_budget: None,
                account_sha256: None,
                image_inputs: Vec::new(),
            };
            let receipt = crate::provider::AttemptReceipt {
                audit,
                intake_expires_at_unix: None,
                intake_prelaunch_checked_at_unix: None,
                dispatch_may_have_begun: false,
                http_status: Some(429),
                http_diagnostic: Some(d),
                rate_limit: retry_after_header.map(|secs| crate::provider::RateLimitDiagnostic {
                    retry_after_seconds: Some(secs),
                    ..Default::default()
                }),
                network_diagnostic: None,
                stream_bytes_observed: 0,
                stream_eof: false,
                event_count: 0,
                response_completed: false,
                reported_terminal_status: None,
                stream_diagnostic: None,
                stream_error_diagnostic: None,
                stream_progress: None,
                response_id: None,
                response_id_sha256: None,
                private_output_items: None,
                web_search: None,
                reported_effort: None,
                previous_reported_effort: None,
                requested_model: Some("gemini-2.5-pro".to_owned()),
                reported_model: None,
                usage: crate::provider::Usage::default(),
                elapsed_ms: 80,
                remote_stop_confirmed: false,
                remote_effects_and_charges_may_remain: false,
                colab_runtime: None,
                observed_id_slot: None,
            };
            ProviderError::Attempt {
                failure: Failure::HttpStatus,
                receipt: Box::new(receipt),
            }
        };

        // 1. Body `http_diagnostic.retry_delay_secs = 42` with no Retry-After header wakes in
        //    [42, 50] (+0..20% deterministic jitter), NOT 5s BACKOFF_SECONDS[0].
        let inv1 = "inv-dw-body-42";
        let rcpt1 = insert_failed_invocation(db, "dw-actor", inv1);
        let err1 = make_direct_wire_429(inv1, None, Some(42));
        assert_eq!(
            schedule(db, "w1", "dw-actor", inv1, &rcpt1, &err1, false).expect("schedule"),
            ScheduleOutcome::Scheduled
        );
        let rec1 = scheduled(db, inv1).expect("scheduled").expect("event");
        let delay1 = rec1["delay_seconds"].as_i64().expect("delay_seconds");
        assert!(
            (42..=50).contains(&delay1),
            "expected body retry_delay_secs=42 (+0..20% jitter), got delay={delay1}"
        );

        // 2. When header retry-after (10s) < body retry_delay_secs (42s), `.max(...)` honors 42s.
        let inv2 = "inv-dw-max-42";
        let rcpt2 = insert_failed_invocation(db, "dw-actor-2", inv2);
        let err2 = make_direct_wire_429(inv2, Some(10), Some(42));
        assert_eq!(
            schedule(db, "w1", "dw-actor-2", inv2, &rcpt2, &err2, false).expect("schedule"),
            ScheduleOutcome::Scheduled
        );
        let rec2 = scheduled(db, inv2).expect("scheduled").expect("event");
        let delay2 = rec2["delay_seconds"].as_i64().expect("delay_seconds");
        assert!(
            (42..=50).contains(&delay2),
            "expected max(header=10, body=42) (+0..20% jitter), got delay={delay2}"
        );

        // 3. `stream_diagnostic.remote_error_type == Some("billing_error")` is treated as hard
        //    quota (excluded from retryable error events and classified as hard quota).
        let sd_billing = crate::provider::StreamDiagnostic {
            stage: "event",
            event_index: Some(1),
            event_type: Some("error"),
            event_type_sha256: None,
            remote_error_type: Some("billing_error"),
            remote_error_code: None,
            remote_error_type_sha256: None,
            remote_error_code_sha256: None,
            incomplete_reason: None,
            incomplete_reason_sha256: None,
            item_status: None,
            rule: "provider_error",
            field: None,
        };
        assert!(!is_error_event_diagnostic(&sd_billing));
        let mut billing_err = make_direct_wire_429("inv-stream-billing", None, None);
        if let ProviderError::Attempt { receipt, .. } = &mut billing_err {
            receipt.http_status = Some(200);
            receipt.http_diagnostic = None;
            receipt.stream_diagnostic = Some(sd_billing);
        }
        assert!(is_hard_quota_provider_error(&billing_err));
    }

    #[test]
    fn runtime_elastic_router_config_change_does_not_reset_operator_reset_seq() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open"}),
                None,
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;
        let actor = "elastic-actor";

        assert_eq!(operator_reset_seq(db, "w1", actor).expect("initial reset"), 0);

        // First real upstream 429 failure sets consecutive_failures = 1.
        let inv1 = "inv-elastic-1";
        let rcpt1 = insert_failed_invocation(db, actor, inv1);
        let err1 = test_acp_429_error(
            inv1,
            Some(10),
            Some(json!({
                "wire": "acp_stdio",
                "attempts": [{ "agent": "gemini_cli", "status": "rate_limited", "http_status": 429 }]
            })),
        );
        assert_eq!(
            schedule(db, "w1", actor, inv1, &rcpt1, &err1, false).expect("schedule 1"),
            ScheduleOutcome::Scheduled
        );
        assert_eq!(
            scheduled(db, inv1).expect("rec 1").expect("event")["consecutive_failures"].as_u64(),
            Some(1)
        );

        // Proactive runtime_elastic_router configuration_changed must NOT bump operator_reset_seq.
        let elastic_seq = store::event(
            db,
            "w1",
            "runtime_elastic_router",
            actor,
            "configuration_changed",
            &json!({"operator": "runtime_elastic_router", "reason": "elastic_rebind:balanced_elastic_spread"}),
            None,
        )
        .expect("emit elastic rebind");
        assert_eq!(
            operator_reset_seq(db, "w1", actor).expect("reset after elastic"),
            0,
            "runtime_elastic_router configuration_changed (seq={elastic_seq}) must not bump operator_reset_seq"
        );

        // Next failure continues incrementing consecutive_failures (2, not reset to 1).
        let inv2 = "inv-elastic-2";
        let rcpt2 = insert_failed_invocation(db, actor, inv2);
        let err2 = test_acp_429_error(
            inv2,
            Some(10),
            Some(json!({
                "wire": "acp_stdio",
                "attempts": [{ "agent": "gemini_cli", "status": "rate_limited", "http_status": 429 }]
            })),
        );
        assert_eq!(
            schedule(db, "w1", actor, inv2, &rcpt2, &err2, false).expect("schedule 2"),
            ScheduleOutcome::Scheduled
        );
        assert_eq!(
            scheduled(db, inv2).expect("rec 2").expect("event")["consecutive_failures"].as_u64(),
            Some(2)
        );

        // Genuine human operator configuration_changed DOES bump operator_reset_seq and reset count.
        let human_seq = store::event(
            db,
            "w1",
            "operator",
            actor,
            "configuration_changed",
            &json!({"operator": "operator", "reason": "manual_model_switch"}),
            None,
        )
        .expect("emit human config change");
        assert_eq!(
            operator_reset_seq(db, "w1", actor).expect("reset after operator"),
            human_seq
        );

        let inv3 = "inv-elastic-3";
        let rcpt3 = insert_failed_invocation(db, actor, inv3);
        let err3 = test_acp_429_error(
            inv3,
            Some(10),
            Some(json!({
                "wire": "acp_stdio",
                "attempts": [{ "agent": "gemini_cli", "status": "rate_limited", "http_status": 429 }]
            })),
        );
        assert_eq!(
            schedule(db, "w1", actor, inv3, &rcpt3, &err3, false).expect("schedule 3"),
            ScheduleOutcome::Scheduled
        );
        assert_eq!(
            scheduled(db, inv3).expect("rec 3").expect("event")["consecutive_failures"].as_u64(),
            Some(1)
        );
    }

    #[test]
    fn local_acp_pacing_does_not_increment_consecutive_failures_before_real_transient_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open"}),
                None,
            )?;
            Ok(())
        })
        .expect("create store");
        let db = &s.db;
        let actor = "mixed-pacing-actor";

        // 13 pure local ACP pacing waits (> MAX_CONSECUTIVE_RECOVERY_ATTEMPTS = 12) must leave
        // consecutive_failures at 0 and track local_acp_pacing_attempts separately.
        for attempt in 1..=13u64 {
            let inv = format!("inv-local-pace-{attempt}");
            let rcpt = insert_failed_invocation(db, actor, &inv);
            let target = now() + 10;
            let err = test_acp_429_error(
                &inv,
                Some(10),
                Some(json!({
                    "wire": "acp_stdio",
                    "earliest_retry_unix": target,
                    "excluded": [
                        { "agent": "opencode", "reason": "velocity_capped", "window": "minute", "retry_after_unix": target }
                    ]
                })),
            );
            assert_eq!(
                schedule(db, "w1", actor, &inv, &rcpt, &err, false).expect("schedule pacing"),
                ScheduleOutcome::Scheduled
            );
            let rec = scheduled(db, &inv).expect("scheduled").expect("event");
            assert_eq!(rec["consecutive_failures"].as_u64(), Some(0));
            assert_eq!(rec["local_acp_pacing_attempts"].as_u64(), Some(attempt));
        }

        // First genuine transient HTTP 503 after 13 local pacing waits must schedule a 5s retry
        // with consecutive_failures = 1 (NOT exhaust immediately and NOT jump to 300s backoff).
        let inv_real = "inv-real-503";
        let rcpt_real = insert_failed_invocation(db, actor, inv_real);
        let mut real_503 = test_acp_429_error(inv_real, None, None);
        if let ProviderError::Attempt { receipt, .. } = &mut real_503 {
            receipt.http_status = Some(503);
        }
        assert_eq!(
            schedule(db, "w1", actor, inv_real, &rcpt_real, &real_503, false)
                .expect("schedule real 503"),
            ScheduleOutcome::Scheduled
        );
        let rec_real = scheduled(db, inv_real).expect("scheduled").expect("event");
        assert_eq!(rec_real["consecutive_failures"].as_u64(), Some(1));
        assert_eq!(
            rec_real["max_consecutive_failures"].as_u64(),
            Some(MAX_CONSECUTIVE_RECOVERY_ATTEMPTS)
        );
        let delay = rec_real["delay_seconds"].as_i64().expect("delay_seconds");
        assert!(
            (5..=6).contains(&delay),
            "first real transient failure after local pacing must use 5s (+0..20% jitter) backoff, got {delay}"
        );
    }

    #[test]
    fn clamp_backward_clock_deadline_anchors_and_prunes_stale_entries() {
        let db = Connection::open_in_memory().expect("in-memory sqlite");
        let base_mono = Instant::now();
        let stored_not_before = 2_000_i64;
        let delay_seconds = 60_i64;

        // Backward wall-clock jump: stored_not_before (2000) - current_unix (1000) = 1000 > 60.
        let clamped_0 = clamp_backward_clock_deadline_at(
            &db,
            "inv-clock-prune",
            stored_not_before,
            delay_seconds,
            1_000,
            base_mono,
        );
        assert_eq!(clamped_0, 1_060);

        // 25s monotonic elapsed with wall clock still backward -> remaining wait shrinks to 35s.
        let clamped_25 = clamp_backward_clock_deadline_at(
            &db,
            "inv-clock-prune",
            stored_not_before,
            delay_seconds,
            1_025,
            base_mono + Duration::from_secs(25),
        );
        assert_eq!(clamped_25, 1_060);

        // Monotonic deadline expired (60s elapsed) -> stays expired on repeated reads within grace.
        let expired_60 = clamp_backward_clock_deadline_at(
            &db,
            "inv-clock-prune",
            stored_not_before,
            delay_seconds,
            1_060,
            base_mono + Duration::from_secs(60),
        );
        assert_eq!(expired_60, 1_060);
        let expired_61 = clamp_backward_clock_deadline_at(
            &db,
            "inv-clock-prune",
            stored_not_before,
            delay_seconds,
            1_061,
            base_mono + Duration::from_secs(61),
        );
        assert_eq!(expired_61, 1_061);

        // Once wall clock catches up past stored_not_before, entry is pruned for this DB.
        let caught_up = clamp_backward_clock_deadline_at(
            &db,
            "inv-clock-prune",
            stored_not_before,
            delay_seconds,
            stored_not_before + 5,
            base_mono + Duration::from_secs(62),
        );
        assert_eq!(caught_up, stored_not_before);
        let db_id = format!("mem:{:p}", unsafe { db.handle() });
        let map = BACKWARD_DEADLINES
            .get_or_init(|| Mutex::new(BTreeMap::new()))
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert!(
            !map.contains_key(&(db_id, "inv-clock-prune".to_owned(), stored_not_before)),
            "wall-clock expired entry must be pruned from BACKWARD_DEADLINES"
        );
    }
}
