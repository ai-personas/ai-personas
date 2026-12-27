use super::*;

// Unknown stream labels are retained as digests rather than free-form provider
// text. Recognize only the exact documented label, never an error-message substring.
fn stream_label(diagnostic: &Value, field: &str, label: &str) -> bool {
    diagnostic[field] == label
        || (diagnostic[field] == "unrecognized"
            && diagnostic[format!("{field}_sha256")]
                == ai_personas::store::sha256_bytes(label.as_bytes()))
}

fn short_msg(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut s: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn failed_attempt(db: &Connection, call: &str, digest: &str) -> neural::Result<Value> {
    let receipt: Value = store::object(db, digest)?;
    if !receipt["audit"].is_object() {
        if let Some(err_msg) = receipt["error"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(json!({
                "receipt": format!("object:{digest}"),
                "connection": "Model provider",
                "http_status": Value::Null,
                "quota": false,
                "rate_limited": false,
                "quota_kind": Value::Null,
                "message": err_msg,
                "rate_limit": Value::Null,
                "summary": short_msg(err_msg, 160),
            }));
        }
        return Ok(Value::Null);
    }
    if receipt["audit"]["invocation_id"] != call || receipt["response_completed"] != false {
        return Ok(Value::Null);
    }
    let http = &receipt["http_diagnostic"];
    let stream = &receipt["stream_diagnostic"];
    let stream_err = &receipt["stream_error_diagnostic"];
    let net = &receipt["network_diagnostic"];
    let transport_profile = receipt["audit"]["transport_profile"]
        .as_str()
        .unwrap_or("");
    let is_local_llm = transport_profile == "local_llm_chat_v1";
    let is_colab_cli = transport_profile == "colab_cli_chat_v1";
    let connection = (!transport_profile.is_empty())
        .then_some(transport_profile)
        .and_then(crate::desktop::providers::transport_label)
        .unwrap_or("Model provider");
    let http_status = receipt["http_status"].as_u64();
    let http_status_u16 = http_status.and_then(|s| u16::try_from(s).ok());
    let stream_progress = receipt.get("stream_progress").filter(|v| !v.is_null());
    let is_local_acp_pacing =
        ai_personas::provider::acp::is_local_acp_concurrency_pacing_backoff(
            http_status_u16,
            stream_progress,
        );
    let is_local_acp_velocity_pacing = is_local_acp_pacing
        && crate::desktop::llm_tracker::store::stream_progress_has_velocity_pacing(
            stream_progress,
        );
    let local_acp_pacing_kind = if is_local_acp_velocity_pacing {
        Some("velocity_cap")
    } else if is_local_acp_pacing {
        Some("concurrency")
    } else {
        None
    };
    let http_msg = http["message"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let lower_msg = http_msg.map(str::to_ascii_lowercase).unwrap_or_default();
    let stream_err_msg = stream_err["message"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let stream_err_lower = stream_err_msg
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let daily_free_quota = !is_local_acp_pacing
        && http_status == Some(429)
        && (lower_msg.contains("free-models-per-day")
            || lower_msg.contains("daily limit")
            || lower_msg.contains("per-day"));
    let credits_quota = !is_local_acp_pacing
        && (http_status == Some(402)
            || (http_status.is_some_and(|s| s >= 400)
                && (lower_msg.contains("insufficient credits")
                    || lower_msg.contains("more credits")
                    || lower_msg.contains("insufficient_quota")
                    || lower_msg.contains("quota exceeded"))));
    let rate_limited = !is_local_acp_pacing && http_status == Some(429) && !daily_free_quota;
    let quota = !is_local_acp_pacing
        && (daily_free_quota
            || credits_quota
            || (http_status.is_some_and(|s| s >= 400)
                && http["body_complete"] == true && http["json_observed"] == true
                && (http["error_type"] == "insufficient_quota" || http["error_code"] == "insufficient_quota"))
            || (stream["stage"] == "event"
                && matches!(stream["event_type"].as_str(), Some("error" | "response.error" | "response.failed"))
                && (stream_label(stream, "remote_error_type", "insufficient_quota")
                    || stream_label(stream, "remote_error_code", "insufficient_quota"))));
    let is_local_stream_error = stream["stage"] == "event"
        && matches!(
            stream["event_type"].as_str(),
            Some("error" | "response.error" | "response.failed")
        )
        && (stream["rule"] == "local_llm_error" || is_local_llm || is_colab_cli);
    let local_stream_overloaded = stream_err_lower.contains("overload")
        || stream_err_lower.contains("busy")
        || stream_err_lower.contains("loading");
    let overloaded_stream = receipt["http_status"] == 200
        && receipt["reported_terminal_status"].is_null()
        && stream["stage"] == "event"
        && matches!(stream["event_type"].as_str(), Some("error" | "response.error"))
        && if is_local_stream_error {
            local_stream_overloaded
        } else {
            stream_label(stream, "remote_error_type", "overloaded_error")
                || stream_label(stream, "remote_error_type", "api_error")
                || stream_label(stream, "remote_error_type", "service_unavailable_error")
                || stream_label(stream, "remote_error_type", "server_error")
                || stream_label(stream, "remote_error_code", "server_is_overloaded")
                || stream_label(stream, "remote_error_code", "server_error")
        };
    let quota_kind = if daily_free_quota {
        Some("daily_free_limit")
    } else if quota {
        Some("insufficient_quota")
    } else if rate_limited {
        Some("rate_limit")
    } else if overloaded_stream {
        Some("overloaded")
    } else {
        None
    };
    let net_has_io_kind = |kind: &str| {
        net["io_kind"].as_str() == Some(kind)
            || net["causes"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| c["io_kind"].as_str() == Some(kind))
    };
    let velocity_retry_secs = stream_progress
        .and_then(|p| p["retry_after_seconds"].as_u64())
        .or_else(|| {
            receipt["rate_limit"]["retry_after"]
                .as_str()
                .and_then(|s| s.trim().trim_end_matches('s').parse::<u64>().ok())
        })
        .filter(|&s| s > 0);
    let summary = if is_local_acp_velocity_pacing {
        Some(match velocity_retry_secs {
            Some(secs) => format!(
                "{connection}: local ToS velocity pacing backoff (retrying after {secs}s)"
            ),
            None => format!(
                "{connection}: local ToS velocity pacing backoff (retrying shortly)"
            ),
        })
    } else if is_local_acp_pacing {
        Some(format!(
            "{connection}: local concurrency pacing backoff (all slots busy; retrying shortly)"
        ))
    } else if daily_free_quota {
        Some(format!(
            "{connection}: daily free-model quota reached (HTTP 429)"
        ))
    } else if quota {
        Some(match http_msg {
            Some(msg) => {
                let short = short_msg(msg, 120);
                format!("{connection}: quota exhausted — {short}")
            }
            None => format!("{connection}: insufficient quota"),
        })
    } else if rate_limited {
        Some(match http_msg {
            Some(msg) => {
                let short = short_msg(msg, 120);
                format!("{connection}: rate limited (HTTP 429) — {short}")
            }
            None => format!("{connection}: rate limited (HTTP 429)"),
        })
    } else if overloaded_stream {
        Some(if is_colab_cli {
            match stream_err_msg {
                Some(msg) => format!("Google Colab server overloaded: {}", short_msg(msg, 120)),
                None => "Google Colab server overloaded (GPU/TPU busy or warming up)".to_owned(),
            }
        } else if is_local_stream_error {
            match stream_err_msg {
                Some(msg) => format!("Local LLM server overloaded: {}", short_msg(msg, 120)),
                None => format!("{connection}: provider reported an overloaded server"),
            }
        } else {
            format!("{connection}: provider reported an overloaded server")
        })
    } else if is_local_stream_error {
        Some(if is_colab_cli {
            match stream_err_msg {
                Some(msg) => format!("Google Colab stream error: {}", short_msg(msg, 140)),
                None => "Google Colab stream error".to_owned(),
            }
        } else {
            match stream_err_msg {
                Some(msg) => format!("Local LLM stream error: {}", short_msg(msg, 140)),
                None => "Local LLM stream error".to_owned(),
            }
        })
    } else if stream["rule"] == "finish_reason_length" {
        Some(if is_colab_cli {
            "Google Colab model hit output length limit".to_owned()
        } else if is_local_llm {
            "Local LLM hit output length limit".to_owned()
        } else {
            format!("{connection}: response hit output length limit")
        })
    } else if stream["rule"] == "empty_local_response" {
        Some(if is_colab_cli {
            "Google Colab returned an empty response".to_owned()
        } else {
            "Local LLM returned an empty response".to_owned()
        })
    } else if stream["rule"] == "eof_unfinished_or_uncompleted" {
        Some(if is_colab_cli {
            "Google Colab bridge closed stream before completing response (VM or tunnel may have disconnected)"
                .to_owned()
        } else if is_local_llm {
            "Local LLM closed stream before completing response".to_owned()
        } else {
            format!("{connection}: stream ended before completing response")
        })
    } else if receipt["http_status"] == 200 && receipt["reported_terminal_status"].is_null()
        && stream["stage"] == "event" && stream["event_type"] == "response.output_item.added"
        && stream["rule"] == "message_added_shape"
    {
        // The diagnostic identifies the failed check, not the raw item or its status.
        let problem = match stream["field"].as_str() {
            Some("status") => Some("a new assistant message had an unsupported status for this recorded call"),
            Some("role") => Some("a new message had an unexpected author role"),
            Some("content") => Some("a new assistant message already contained text"),
            _ => None,
        };
        problem.map(|problem| {
            match (stream["event_index"].as_u64(), receipt["event_count"].as_u64()) {
                (Some(i), Some(n)) if i > 0 && i <= n => format!("{connection}: {problem} (stream event {i})"),
                _ => format!("{connection}: {problem}"),
            }
        })
    } else if let Some(status) = http_status.filter(|&s| s >= 400) {
        let context_limit = http["error_code"] == "context_length_exceeded"
            || (lower_msg.contains("context")
                && (lower_msg.contains("size")
                    || lower_msg.contains("length")
                    || lower_msg.contains("limit")
                    || lower_msg.contains("exceed")
                    || lower_msg.contains("too long")
                    || lower_msg.contains("n_ctx")));
        let loading_model = lower_msg.contains("loading model")
            || lower_msg.contains("loading")
            || http["error_type"] == "unavailable_error";
        Some(match status {
            503 if is_colab_cli && loading_model => {
                "Google Colab server is still loading model (HTTP 503)".to_owned()
            }
            503 if is_local_llm && loading_model => {
                "Local LLM server is still loading model (HTTP 503)".to_owned()
            }
            502 | 503 | 504 if is_colab_cli => {
                format!(
                    "Google Colab tunnel or runtime unavailable (HTTP {status}) — check Colab status in Connection Settings"
                )
            }
            401 | 403 if is_colab_cli => {
                format!(
                    "Google Colab bridge authentication failed (HTTP {status}) — reconnect Google Colab in Connection Settings"
                )
            }
            400 if context_limit => {
                let base = if is_colab_cli {
                    "Google Colab context limit exceeded (HTTP 400)".to_owned()
                } else if is_local_llm {
                    "Local LLM context limit exceeded (HTTP 400)".to_owned()
                } else {
                    format!("{connection}: context limit exceeded (HTTP 400)")
                };
                match http_msg {
                    Some(msg) if !msg.is_empty() => format!("{base}: {msg}"),
                    _ => base,
                }
            }
            404 if http_msg.is_none() => {
                if is_colab_cli {
                    "Google Colab model or endpoint not found (HTTP 404) — verify active model in Connection Settings"
                        .to_owned()
                } else if is_local_llm {
                    "Local LLM model or endpoint not found (HTTP 404)".to_owned()
                } else {
                    format!("{connection}: model or endpoint not found (HTTP 404)")
                }
            }
            _ => match http_msg {
                Some(msg) => format!("{connection}: HTTP {status}: {}", short_msg(msg, 120)),
                None => format!("{connection}: HTTP {status}"),
            },
        })
    } else if net.is_object() {
        let is_connect = net["is_connect"] == true;
        let is_timeout = net["is_timeout"] == true;
        let is_body = net["is_body"] == true;
        let stage = net["stage"].as_str().unwrap_or("");
        let conn_refused = net_has_io_kind("ConnectionRefused");
        let timed_out_io = net_has_io_kind("TimedOut");
        let conn_reset = net_has_io_kind("ConnectionReset")
            || net_has_io_kind("BrokenPipe")
            || net_has_io_kind("UnexpectedEof");
        Some(if is_colab_cli {
            if is_connect || conn_refused {
                "Google Colab bridge unreachable (connection refused) — start or reconnect Google Colab in Connection Settings"
                    .to_owned()
            } else if is_timeout || timed_out_io {
                "Google Colab timed out waiting for response (remote VM load, prompt prefill, or bridge stall)"
                    .to_owned()
            } else if conn_reset || is_body || stage == "reading_response_body" {
                "Google Colab bridge connection dropped while reading response stream (Colab VM or tunnel disconnected)"
                    .to_owned()
            } else {
                "Google Colab network error while contacting local loopback bridge".to_owned()
            }
        } else if is_local_llm {
            if is_connect || conn_refused {
                "Local LLM server unreachable (connection refused) — start it in Connection Settings"
                    .to_owned()
            } else if is_timeout || timed_out_io {
                "Local LLM timed out waiting for response (prompt prefill or model load took too long)"
                    .to_owned()
            } else if conn_reset || is_body || stage == "reading_response_body" {
                "Local LLM connection dropped while reading response stream".to_owned()
            } else {
                "Local LLM network error while contacting local server".to_owned()
            }
        } else if is_timeout || timed_out_io {
            if stage == "reading_response_body" {
                format!("{connection}: timed out while reading response stream")
            } else {
                format!("{connection}: request timed out waiting for response")
            }
        } else if is_connect || conn_refused {
            format!("{connection}: could not connect to provider (connection refused or unreachable)")
        } else if conn_reset || is_body || stage == "reading_response_body" {
            format!("{connection}: connection dropped while reading response stream")
        } else {
            format!("{connection}: network error while contacting provider")
        })
    } else if let Some(msg) = stream_err_msg {
        Some(format!("{connection}: stream error: {}", short_msg(msg, 140)))
    } else {
        None
    };
    Ok(json!({
        "receipt": format!("object:{digest}"),
        "connection": connection,
        "http_status": http_status,
        "quota": quota,
        "rate_limited": rate_limited,
        "local_acp_pacing": is_local_acp_pacing,
        "local_acp_pacing_kind": local_acp_pacing_kind,
        "quota_kind": quota_kind,
        "message": http_msg.or(stream_err_msg).or_else(|| {
            is_local_acp_pacing
                .then(|| {
                    stream_progress
                        .and_then(|p| p["error"].as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .flatten()
        }),
        "rate_limit": if is_local_acp_pacing {
            Value::Null
        } else {
            receipt.get("rate_limit").cloned().unwrap_or(Value::Null)
        },
        "summary": summary,
    }))
}

pub(super) fn for_event(
    db: &Connection, actor: &str, work: &str, target: &str, invocation: Option<&str>, body: &Value,
) -> neural::Result<Value> {
    let Some(call) = invocation else { return Ok(Value::Null) };
    let Some(digest) = body["receipt"].as_str().and_then(|v| v.strip_prefix("object:")) else {
        return Ok(Value::Null);
    };
    if actor != "runtime" || body["invocation"] != call {
        return Ok(Value::Null);
    }
    let matches: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM invocations WHERE id=?1 AND work=?2 AND actor=?3
         AND state='provider_failed' AND receipt=?4)", (call, work, target, digest), |r| r.get(0),
    )?;
    if matches { failed_attempt(db, call, digest) } else { Ok(Value::Null) }
}

/// Show the last call beside a current runtime pause. A previous failure must
/// not replace a newer success, an unrelated operator pause, or the control reason.
pub(super) fn for_holds(db: &Connection, status: &mut Value) -> neural::Result<()> {
    let mut latest = db.prepare(
        "SELECT id,state,receipt FROM invocations WHERE actor=?1 ORDER BY updated DESC LIMIT 1",
    )?;
    for control in status["controls"].as_array_mut().into_iter().flatten() {
        if control["state"] != "paused" || control["origin"]["kind"] != "runtime" {
            continue;
        }
        let Some(actor) = control["scope"].as_str().and_then(|v| v.strip_prefix("persona:")) else { continue };
        let row: Option<(String, String, Option<String>)> =
            latest.query_row([actor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
        if let Some((call, state, Some(digest))) = row {
            if state == "provider_failed" {
                let failed = failed_attempt(db, &call, &digest)?;
                if failed["local_acp_pacing"] != true {
                    control["last_failed_call"] = failed;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_failure_db(call_id: &str, receipt: Value) -> (Connection, String) {
        let db = Connection::open_in_memory().expect("open in-memory db");
        db.execute_batch(
            "CREATE TABLE objects (digest TEXT PRIMARY KEY, bytes BLOB NOT NULL);
             CREATE TABLE invocations (
                 id TEXT PRIMARY KEY,
                 work TEXT NOT NULL,
                 actor TEXT NOT NULL,
                 state TEXT NOT NULL,
                 created INTEGER NOT NULL,
                 updated INTEGER NOT NULL,
                 receipt TEXT
             );",
        )
        .expect("create tables");
        let bytes = serde_json::to_vec(&receipt).expect("serialize receipt");
        let digest = ai_personas::store::sha256_bytes(&bytes);
        db.execute(
            "INSERT INTO objects (digest, bytes) VALUES (?1, ?2)",
            rusqlite::params![digest, bytes],
        )
        .expect("insert object");
        db.execute(
            "INSERT INTO invocations (id, work, actor, state, created, updated, receipt)
             VALUES (?1, 'work-1', 'ada', 'provider_failed', 1700000000, 1700000010, ?2)",
            rusqlite::params![call_id, digest],
        )
        .expect("insert invocation");
        (db, digest)
    }

    #[test]
    fn local_acp_pacing_429_is_not_classified_as_quota_or_rate_limit_failure() {
        let (db, digest) = seed_failure_db(
            "call-pacing",
            json!({
                "audit": {
                    "invocation_id": "call-pacing",
                    "transport_profile": "acp_stdio_v1"
                },
                "response_completed": false,
                "http_status": 429,
                "stream_progress": {
                    "wire": "acp_stdio",
                    "error": "ACP surface `antigravity` concurrency full (2/2)",
                    "attempts": [
                        {
                            "agent": "antigravity",
                            "status": "concurrency_full",
                            "outcome": "concurrency_full"
                        },
                        {
                            "agent": "opencode",
                            "status": "skipped_degraded_overflow",
                            "outcome": "skipped_degraded_overflow"
                        }
                    ]
                }
            }),
        );

        let classified = failed_attempt(&db, "call-pacing", &digest).expect("classify pacing");
        assert_eq!(classified["local_acp_pacing"], true);
        assert_eq!(classified["local_acp_pacing_kind"], "concurrency");
        assert_eq!(classified["quota"], false);
        assert_eq!(classified["rate_limited"], false);
        assert!(classified["quota_kind"].is_null());
        let summary = classified["summary"].as_str().unwrap_or("");
        assert!(!summary.to_ascii_lowercase().contains("rate limited"));
        assert!(!summary.contains("429"));

        let mut status = json!({
            "controls": [{
                "scope": "persona:ada",
                "state": "paused",
                "origin": { "kind": "runtime" }
            }]
        });
        for_holds(&db, &mut status).expect("for_holds");
        assert!(status["controls"][0]["last_failed_call"].is_null());
    }

    #[test]
    fn local_acp_velocity_pacing_429_emits_velocity_summary_and_kind() {
        let (db, digest) = seed_failure_db(
            "call-vel-pacing",
            json!({
                "audit": {
                    "invocation_id": "call-vel-pacing",
                    "transport_profile": "acp_stdio_v1"
                },
                "response_completed": false,
                "http_status": 429,
                "stream_progress": {
                    "wire": "acp_stdio",
                    "retry_after_seconds": 120,
                    "error": "All installed ACP harnesses are cooling down or at velocity capacity; retrying after 120s.",
                    "excluded": [
                        {
                            "agent": "antigravity",
                            "reason": "velocity_capped",
                            "retry_after_unix": 1700000120
                        }
                    ]
                }
            }),
        );

        let classified =
            failed_attempt(&db, "call-vel-pacing", &digest).expect("classify velocity pacing");
        assert_eq!(classified["local_acp_pacing"], true);
        assert_eq!(classified["local_acp_pacing_kind"], "velocity_cap");
        assert_eq!(classified["quota"], false);
        assert_eq!(classified["rate_limited"], false);
        assert!(classified["quota_kind"].is_null());
        let summary = classified["summary"].as_str().unwrap_or("");
        assert!(
            summary.contains("local ToS velocity pacing backoff (retrying after 120s)"),
            "unexpected summary: {summary}"
        );
        assert!(!summary.to_ascii_lowercase().contains("all slots busy"));

        let mut status = json!({
            "controls": [{
                "scope": "persona:ada",
                "state": "paused",
                "origin": { "kind": "runtime" }
            }]
        });
        for_holds(&db, &mut status).expect("for_holds");
        assert!(status["controls"][0]["last_failed_call"].is_null());

        let (db_lease, digest_lease) = seed_failure_db(
            "call-vel-lease",
            json!({
                "audit": {
                    "invocation_id": "call-vel-lease",
                    "transport_profile": "acp_stdio_v1"
                },
                "response_completed": false,
                "http_status": 429,
                "rate_limit": { "retry_after": "45s" },
                "stream_progress": {
                    "wire": "acp_stdio",
                    "error": "surface 'antigravity' velocity budget exhausted",
                    "attempts": [
                        {
                            "agent": "antigravity",
                            "status": "lease_denied",
                            "outcome": "lease_denied",
                            "detail": "surface 'antigravity' velocity budget exhausted (10/10h)"
                        }
                    ]
                }
            }),
        );
        let classified_lease =
            failed_attempt(&db_lease, "call-vel-lease", &digest_lease).expect("classify lease vel");
        assert_eq!(classified_lease["local_acp_pacing"], true);
        assert_eq!(classified_lease["local_acp_pacing_kind"], "velocity_cap");
        let summary_lease = classified_lease["summary"].as_str().unwrap_or("");
        assert!(summary_lease.contains("local ToS velocity pacing backoff (retrying after 45s)"));
        assert!(!summary_lease.to_ascii_lowercase().contains("all slots busy"));
    }

    #[test]
    fn genuine_acp_429_remains_classified_as_rate_limited() {
        let (db, digest) = seed_failure_db(
            "call-real-429",
            json!({
                "audit": {
                    "invocation_id": "call-real-429",
                    "transport_profile": "acp_stdio_v1"
                },
                "response_completed": false,
                "http_status": 429,
                "stream_progress": {
                    "wire": "acp_stdio",
                    "error": "upstream HTTP 429 rate limited",
                    "attempts": [
                        {
                            "agent": "gemini_cli",
                            "status": "rate_limited",
                            "outcome": "rate_limited",
                            "http_status": 429
                        }
                    ]
                }
            }),
        );

        let classified = failed_attempt(&db, "call-real-429", &digest).expect("classify 429");
        assert_eq!(classified["local_acp_pacing"], false);
        assert!(classified["local_acp_pacing_kind"].is_null());
        assert_eq!(classified["rate_limited"], true);
        assert_eq!(classified["quota_kind"], "rate_limit");
    }
}
