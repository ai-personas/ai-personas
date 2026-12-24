use super::{
    context::{self, Snapshot},
    failure, now, operations, recovery,
    protocol::*,
    store::{self, Store},
    tools, Result,
};
use crate::{
    persona_model::{FeatureContract, ModelPackage},
    provider::{self, ModelProvider},
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};
mod pdf;
mod returned_file;
use returned_file::{PreparedReturnedFile, ReturnedFile};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, clap::Args)]
#[serde(deny_unknown_fields)]
pub struct AuthRoute {
    #[arg(long)]
    pub codex_executable: PathBuf,
    #[arg(long)]
    pub host_home: PathBuf,
    #[arg(long)]
    pub codex_home: PathBuf,
}
impl AuthRoute {
    pub(super) fn canonical(self) -> Result<Self> {
        Ok(Self {
            codex_executable: self.codex_executable.canonicalize()?,
            host_home: self.host_home.canonicalize()?,
            codex_home: self.codex_home.canonicalize()?,
        })
    }

    pub(super) fn settings(&self, model: &str, effort: &str) -> Result<provider::DirectSettings> {
        Ok(crate::auth::codex_adapter::configure_codex(
            &self.codex_executable, &self.host_home, &self.codex_home, model, effort,
        )?)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRemoteEndpointConfig {
    pub endpoint_base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub custom_headers: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub working_directory: PathBuf,
    pub auth_route: Option<AuthRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openrouter_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_endpoint: Option<WorkspaceRemoteEndpointConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_llm: Option<crate::local_llm::WorkspaceLocalLlmConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colab_cli: Option<crate::colab_cli::WorkspaceColabConfig>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_local_proxy_env: bool,
}

impl Config {
    pub fn validate_route_exclusivity(&self) -> Result<()> {
        let active_routes = usize::from(self.auth_route.is_some())
            + usize::from(self.platform_key_file.is_some())
            + usize::from(self.openrouter_key_file.is_some())
            + usize::from(self.anthropic_key_file.is_some())
            + usize::from(self.gemini_key_file.is_some())
            + usize::from(self.remote_endpoint.is_some())
            + usize::from(self.local_llm.is_some())
            + usize::from(self.colab_cli.is_some());
        if active_routes > 1 {
            return Err(failure(
                "Workspace runtime configuration specifies multiple mutually exclusive provider routes",
            ));
        }
        if let Some(remote) = &self.remote_endpoint {
            if remote.key_file.is_some()
                && remote
                    .api_key_env
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
            {
                return Err(failure(
                    "Remote endpoint configuration cannot specify both key_file and api_key_env",
                ));
            }
        }
        Ok(())
    }
}

pub(super) fn emit_runner_jsonl(mut event: Value) {
    if let Some(obj) = event.as_object_mut() {
        obj.entry("ts_unix".to_owned())
            .or_insert_with(|| json!(now()));
    }
    eprintln!("{event}");
}

fn round_pct_2dp(pct: Option<f32>) -> Option<f64> {
    pct.filter(|v| v.is_finite()).map(|v| {
        let rounded = (f64::from(v) * 100.0).round() / 100.0;
        if rounded == 0.0 {
            0.0
        } else {
            rounded
        }
    })
}

fn is_box_drawing_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{2500}'..='\u{257F}' | '\u{2771}' | '\u{25B2}' | '\u{25BC}'
    )
}

fn strip_ansi_sequences(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\x1b') {
        return std::borrow::Cow::Borrowed(text);
    }
    static ANSI_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = ANSI_RE.get_or_init(|| {
        regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("valid ANSI regex")
    });
    re.replace_all(text, "")
}

fn contains_rich_or_traceback(text: &str) -> bool {
    if text.chars().any(is_box_drawing_char) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("traceback (most recent call last)")
        || lower.contains("log tail:")
        || lower.contains("[kernel-proxy]")
        || lower.contains("[kernel_proxy]")
        || (text.contains("File \"") && text.contains("\", line "))
    {
        return true;
    }
    static ASCII_GUTTER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = ASCII_GUTTER_RE.get_or_init(|| {
        regex::Regex::new(r"\|\s*(?:>\s*)?\d{1,6}\s*\|").expect("valid ASCII Rich gutter regex")
    });
    re.is_match(text)
}

fn is_box_border_or_noise_segment(seg: &str) -> bool {
    let trimmed = seg.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|c| {
        c.is_whitespace()
            || is_box_drawing_char(c)
            || matches!(c, '|' | '-' | '=' | '+' | '_' | '^' | '~' | '>' | '<' | '.')
    }) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("traceback (most recent call last)")
        || (trimmed.starts_with("File \"") && trimmed.contains("\", line "))
        || lower.starts_with("=== jupyter kernel proxy")
        || lower.starts_with("openssh_")
        || lower.starts_with("debug1:")
        || lower.starts_with("debug2:")
        || lower.starts_with("debug3:")
        || lower.starts_with("warning: permanently added")
        || lower.starts_with("authenticated to ")
        || lower.starts_with("transferred: ")
    {
        return true;
    }
    static PY_LOC_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let loc_re = PY_LOC_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)^\S*\.py:\d+\s+in\s+\S+").expect("valid python location regex")
    });
    loc_re.is_match(trimmed)
}

fn is_routine_proxy_startup_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    let is_proxy_line = lower.starts_with("[kernel-proxy]")
        || lower.starts_with("[kernel_proxy]")
        || lower.starts_with("kernel-proxy:")
        || lower.starts_with("starting jupyter kernel")
        || lower.starts_with("listening on http://127.0.0.1")
        || lower.starts_with("proxy listening");
    if !is_proxy_line {
        return false;
    }
    let has_error_signal = lower.contains("error")
        || lower.contains("failed")
        || lower.contains("exception")
        || lower.contains("lost")
        || lower.contains("closed")
        || lower.contains("refused")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("kernel slot")
        || lower.contains("exited")
        || lower.contains("prematurely")
        || lower.contains("unreachable")
        || lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("429")
        || lower.contains("408")
        || lower.contains("401")
        || lower.contains("403")
        || lower.contains("cannot")
        || lower.contains("unable")
        || lower.contains("denied")
        || lower.contains("unavailable")
        || lower.contains("killed")
        || lower.contains("abort")
        || lower.contains("died")
        || lower.contains("broken")
        || lower.contains("eof")
        || lower.contains("reset")
        || lower.contains("disconnected")
        || lower.contains("rejected")
        || lower.contains("not found");
    !has_error_signal
}

fn looks_like_error_diagnostic_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error:")
        || lower.contains("\"error\"")
        || lower.contains("exception:")
        || lower.contains("connection was lost")
        || lower.contains("connection reset")
        || lower.contains("connection refused")
        || lower.contains("connection closed")
        || lower.contains("broken pipe")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("kernel slot")
        || lower.contains("exited prematurely")
        || lower.contains("exited during")
        || lower.contains("/health returned")
        || lower.contains("unreachable")
        || lower.contains("failed")
        || lower.contains("unavailable")
        || lower.contains("bad gateway")
        || lower.contains("http 500")
        || lower.contains("http 429")
        || lower.contains("http 408")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("kernel died")
        || lower.contains("kernel busy")
        || lower.contains("channel closed")
        || lower.contains("unexpected eof")
        || lower.contains("early eof")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("rejected")
        || lower.contains("not found")
        || lower.contains("refused")
        || lower.contains("disconnected")
}

fn strip_kernel_proxy_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    trimmed
        .strip_prefix("[kernel-proxy]")
        .or_else(|| trimmed.strip_prefix("[kernel_proxy]"))
        .or_else(|| trimmed.strip_prefix("kernel-proxy:"))
        .map(str::trim)
        .unwrap_or(trimmed)
}

fn strip_rich_inline(text: &str) -> String {
    static UNICODE_GUTTER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let unicode_gutter_re = UNICODE_GUTTER_RE.get_or_init(|| {
        regex::Regex::new(r"[│┃]\s*(?:[❱>]\s*)?\d{1,6}\s*[│┃][^│┃\n]*[│┃]?")
            .expect("valid Unicode Rich gutter regex")
    });
    static ASCII_GUTTER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let ascii_gutter_re = ASCII_GUTTER_RE.get_or_init(|| {
        regex::Regex::new(r"\|\s*(?:>\s*)?\d{1,6}\s*\|[^|\n]*\|?")
            .expect("valid ASCII Rich gutter regex")
    });
    static BOX_LINE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let box_line_re = BOX_LINE_RE.get_or_init(|| {
        regex::Regex::new(r"[│┃][^│┃\n]*[│┃]").expect("valid Rich box line regex")
    });
    static BORDER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let border_re = BORDER_RE.get_or_init(|| {
        regex::Regex::new(r"[┌└├╭╰][^\n]*?[┐┘┤╮╯]|[┌└├╭╰][─━═\-_= ]+|[─━═]{3,}")
            .expect("valid Rich border regex")
    });

    let step1 = unicode_gutter_re.replace_all(text, " ");
    let step2 = ascii_gutter_re.replace_all(&step1, " ");
    let step3 = box_line_re.replace_all(&step2, |caps: &regex::Captures<'_>| {
        let inner = caps
            .get(0)
            .map_or("", |m| m.as_str())
            .trim_matches(|c| matches!(c, '│' | '┃'))
            .trim();
        if !inner.is_empty()
            && !is_box_border_or_noise_segment(inner)
            && looks_like_error_diagnostic_line(inner)
        {
            format!(" {inner} ")
        } else {
            " ".to_owned()
        }
    });
    let step4 = border_re.replace_all(&step3, " ");
    let mut out = String::with_capacity(step4.len());
    for ch in step4.chars() {
        if is_box_drawing_char(ch) {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn clean_rich_fragment(text: &str) -> String {
    let stripped = strip_rich_inline(text);
    let mut kept: Vec<String> = Vec::new();
    let mut skip_next_py_code_line = false;
    for raw_line in stripped.lines() {
        let line_trimmed = raw_line.trim();
        if line_trimmed.is_empty() {
            skip_next_py_code_line = false;
            continue;
        }
        if line_trimmed.starts_with("File \"") && line_trimmed.contains("\", line ") {
            skip_next_py_code_line = true;
            continue;
        }
        if skip_next_py_code_line {
            skip_next_py_code_line = false;
            if raw_line.starts_with("    ") && !looks_like_error_diagnostic_line(line_trimmed) {
                continue;
            }
        }
        for raw_piece in raw_line.split(" | ") {
            let mut trimmed = raw_piece.trim().trim_matches('|').trim();
            if let Some(tb_idx) = trimmed
                .to_ascii_lowercase()
                .find("traceback (most recent call last)")
            {
                if tb_idx > 0 {
                    trimmed = trimmed[..tb_idx].trim();
                } else {
                    continue;
                }
            }
            if trimmed.is_empty()
                || is_box_border_or_noise_segment(trimmed)
                || is_routine_proxy_startup_line(trimmed)
            {
                continue;
            }
            let cleaned = strip_kernel_proxy_prefix(trimmed);
            if cleaned.is_empty() || is_box_border_or_noise_segment(cleaned) {
                continue;
            }
            let normalized = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
            if !normalized.is_empty()
                && kept.last().map(String::as_str) != Some(normalized.as_str())
            {
                kept.push(normalized);
            }
        }
    }
    let mut joined = String::new();
    for part in kept {
        if joined.is_empty() {
            joined.push_str(&part);
        } else if joined.ends_with('(')
            || part.starts_with(')')
            || part.starts_with('.')
            || part.starts_with(',')
        {
            joined.push_str(&part);
        } else if joined.ends_with(':') {
            if part.starts_with("(exit ") {
                joined.pop();
            }
            joined.push(' ');
            joined.push_str(&part);
        } else {
            joined.push_str("; ");
            joined.push_str(&part);
        }
    }
    let joined = joined
        .replace(" ()", "")
        .replace("()", "")
        .replace("( ", "(")
        .replace(" )", ")");
    let mut collapsed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    while collapsed.ends_with(':') || collapsed.ends_with(';') || collapsed.ends_with('(') {
        collapsed.pop();
        collapsed = collapsed.trim_end().to_owned();
    }
    collapsed
}

fn find_log_tail_split(text: &str) -> Option<(&str, &str)> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("log tail:")?;
    let before = text.get(..idx)?;
    let after = text.get(idx + "log tail:".len()..)?;
    Some((before, after))
}

fn extract_tail_diagnostic(tail: &str) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    let mut skip_next_py_code_line = false;
    for raw_line in tail.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            skip_next_py_code_line = false;
            continue;
        }
        if trimmed.starts_with("File \"") && trimmed.contains("\", line ") {
            skip_next_py_code_line = true;
            continue;
        }
        if skip_next_py_code_line {
            skip_next_py_code_line = false;
            if raw_line.starts_with("    ") && !looks_like_error_diagnostic_line(trimmed) {
                continue;
            }
        }
        if is_box_border_or_noise_segment(trimmed) || is_routine_proxy_startup_line(trimmed) {
            continue;
        }
        let cleaned = clean_rich_fragment(trimmed);
        if cleaned.is_empty()
            || is_box_border_or_noise_segment(&cleaned)
            || is_routine_proxy_startup_line(&cleaned)
        {
            continue;
        }
        if candidates.last().map(String::as_str) != Some(cleaned.as_str()) {
            candidates.push(cleaned);
        }
    }
    let best = candidates
        .iter()
        .rev()
        .find(|line| looks_like_error_diagnostic_line(line))
        .or_else(|| candidates.last())?;
    Some(clip_reason(best, 180))
}

fn extract_fallback_diagnostic(text: &str) -> Option<String> {
    let mut best_diag: Option<String> = None;
    let mut last_meaningful: Option<String> = None;
    for raw_line in text.lines() {
        let mut stripped = String::with_capacity(raw_line.len());
        for ch in raw_line.chars() {
            if is_box_drawing_char(ch) {
                stripped.push(' ');
            } else {
                stripped.push(ch);
            }
        }
        let cleaned = strip_kernel_proxy_prefix(stripped.trim())
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if cleaned.is_empty() || is_box_border_or_noise_segment(&cleaned) {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if lower == "log tail:" || lower == "log tail" {
            continue;
        }
        if looks_like_error_diagnostic_line(&cleaned) {
            best_diag = Some(cleaned);
        } else if !is_routine_proxy_startup_line(raw_line) {
            last_meaningful = Some(cleaned);
        }
    }
    best_diag
        .or(last_meaningful)
        .map(|s| clip_reason(&s, 220))
}

fn sanitize_user_facing_error_with_live(
    raw: &str,
    live: &crate::secret_hygiene::LiveSecretSet,
) -> String {
    let de_ansi = strip_ansi_sequences(raw);
    let trimmed = de_ansi.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Redact before any Rich/traceback extraction or clipping so secrets spanning
    // truncation boundaries can never leak partially.
    let redacted = crate::secret_hygiene::redact_text(trimmed, live).text;
    let text = redacted.trim();
    if text.is_empty() {
        return String::new();
    }
    if !contains_rich_or_traceback(text) {
        return text.to_owned();
    }
    let result = if let Some((headline_raw, tail_raw)) = find_log_tail_split(text) {
        let headline = clean_rich_fragment(headline_raw);
        let diag = extract_tail_diagnostic(tail_raw);
        match (headline.is_empty(), diag) {
            (false, Some(d))
                if !headline
                    .to_ascii_lowercase()
                    .contains(&d.to_ascii_lowercase()) =>
            {
                let head_clean = clip_reason(headline.trim_end_matches('.'), 220);
                format!("{head_clean} — {d}")
            }
            (false, _) => headline,
            (true, Some(d)) => d,
            (true, None) => extract_fallback_diagnostic(headline_raw)
                .or_else(|| extract_fallback_diagnostic(tail_raw))
                .unwrap_or_else(|| "Colab loopback bridge failed".to_owned()),
        }
    } else {
        let cleaned = clean_rich_fragment(text);
        if cleaned.is_empty() {
            extract_fallback_diagnostic(text)
                .unwrap_or_else(|| "Runtime execution failed".to_owned())
        } else {
            cleaned
        }
    };
    clip_reason(&result, 420)
}

pub(super) fn sanitize_user_facing_error(raw: &str) -> String {
    let live = crate::secret_hygiene::collect_live_secrets(&[]);
    sanitize_user_facing_error_with_live(raw, &live)
}

pub(super) fn sanitize_user_facing_error_for_db(
    db: &rusqlite::Connection,
    raw: &str,
) -> String {
    let live = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    sanitize_user_facing_error_with_live(raw, &live)
}

fn canonical_state_root(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn snapshot_work_reference(data: &Value) -> Option<&str> {
    data["work"]["reference"]
        .as_str()
        .or_else(|| data["commission"]["work"]["reference"].as_str())
}

const CONSTRAINED_GPU_HEAVY_PROMPT_BYTES: usize = 64_000;
const ENDPOINT_HEALTH_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const CONTROL_STOP_CACHE_TTL: std::time::Duration = std::time::Duration::from_millis(500);
const DISPATCH_WAIT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

const DISPATCH_TIER_DIRECT_OPERATOR: u8 = 0;
const DISPATCH_TIER_URGENT_OR_BROADCAST: u8 = 1;
const DISPATCH_TIER_READY: u8 = 2;
const DISPATCH_TIER_BACKGROUND: u8 = 3;

struct PriorityWaiter {
    actor: Option<String>,
    current_tier: std::sync::atomic::AtomicU8,
    notify: tokio::sync::Notify,
    granted: std::sync::atomic::AtomicBool,
    canceled: std::sync::atomic::AtomicBool,
}

struct PrioritySemState {
    available: usize,
    in_flight: usize,
    max_permits: usize,
    next_seq: u64,
    waiters: std::collections::BTreeMap<(u8, u64), Arc<PriorityWaiter>>,
    tier1_streak: u8,
}

impl PrioritySemState {
    fn pop_next_waiter(&mut self) -> Option<Arc<PriorityWaiter>> {
        let (&(min_tier, _), _) = self.waiters.first_key_value()?;
        if min_tier == DISPATCH_TIER_DIRECT_OPERATOR {
            return self.waiters.pop_first().map(|(_, w)| w);
        }
        if min_tier == DISPATCH_TIER_URGENT_OR_BROADCAST {
            let tier2_key = self
                .waiters
                .range((DISPATCH_TIER_READY, 0u64)..=(DISPATCH_TIER_READY, u64::MAX))
                .next()
                .map(|(&k, _)| k);
            if self.tier1_streak >= 2 {
                if let Some(k2) = tier2_key {
                    self.tier1_streak = 0;
                    return self.waiters.remove(&k2);
                }
            }
            self.tier1_streak = self.tier1_streak.saturating_add(1);
            return self.waiters.pop_first().map(|(_, w)| w);
        }
        self.tier1_streak = 0;
        self.waiters.pop_first().map(|(_, w)| w)
    }

    fn release_one(&mut self) -> Option<Arc<PriorityWaiter>> {
        debug_assert!(self.in_flight > 0);
        self.in_flight = self.in_flight.saturating_sub(1);
        if self.in_flight < self.max_permits {
            self.available = self.max_permits - self.in_flight;
            while self.available > 0 {
                let Some(waiter) = self.pop_next_waiter() else {
                    break;
                };
                if waiter.canceled.load(std::sync::atomic::Ordering::Acquire) {
                    continue;
                }
                self.available -= 1;
                self.in_flight += 1;
                waiter
                    .granted
                    .store(true, std::sync::atomic::Ordering::Release);
                return Some(waiter);
            }
        } else {
            self.available = 0;
        }
        None
    }
}

struct PrioritySemaphore {
    state: std::sync::Mutex<PrioritySemState>,
}

struct PriorityPermit<'a> {
    sem: &'a PrioritySemaphore,
}

impl Drop for PriorityPermit<'_> {
    fn drop(&mut self) {
        let to_wake = {
            let mut state = self
                .sem
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.release_one()
        };
        if let Some(waiter) = to_wake {
            waiter.notify.notify_one();
        }
    }
}

struct PriorityWaiterGuard<'a> {
    sem: &'a PrioritySemaphore,
    seq: u64,
    waiter: Arc<PriorityWaiter>,
    consumed: bool,
}

impl Drop for PriorityWaiterGuard<'_> {
    fn drop(&mut self) {
        if self.consumed {
            return;
        }
        let to_wake = {
            let mut state = self
                .sem
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.waiter
                .canceled
                .store(true, std::sync::atomic::Ordering::Release);
            let cur_key = (
                self.waiter
                    .current_tier
                    .load(std::sync::atomic::Ordering::Acquire),
                self.seq,
            );
            if state.waiters.remove(&cur_key).is_some() {
                None
            } else if self
                .waiter
                .granted
                .load(std::sync::atomic::Ordering::Acquire)
            {
                state.release_one()
            } else {
                None
            }
        };
        if let Some(waiter) = to_wake {
            waiter.notify.notify_one();
        }
    }
}

impl PrioritySemaphore {
    fn new(permits: usize) -> Self {
        let max_permits = permits.clamp(1, 16);
        Self {
            state: std::sync::Mutex::new(PrioritySemState {
                available: max_permits,
                in_flight: 0,
                max_permits,
                next_seq: 0,
                waiters: std::collections::BTreeMap::new(),
                tier1_streak: 0,
            }),
        }
    }

    fn sync_permits(&self, new_max: usize) {
        let new_max = new_max.clamp(1, 16);
        let mut to_wake = Vec::new();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.max_permits = new_max;
            state.available = state.max_permits.saturating_sub(state.in_flight);
            while state.available > 0 {
                let Some(waiter) = state.pop_next_waiter() else {
                    break;
                };
                if waiter.canceled.load(std::sync::atomic::Ordering::Acquire) {
                    continue;
                }
                state.available -= 1;
                state.in_flight += 1;
                waiter
                    .granted
                    .store(true, std::sync::atomic::Ordering::Release);
                to_wake.push(waiter);
            }
        }
        for waiter in to_wake {
            waiter.notify.notify_one();
        }
    }

    fn promote_actor(&self, actor: &str, new_tier: u8) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let to_promote: Vec<(u8, u64)> = state
            .waiters
            .iter()
            .filter_map(|(&k, w)| {
                (k.0 > new_tier && w.actor.as_deref() == Some(actor)).then_some(k)
            })
            .collect();
        for old_key in to_promote {
            if let Some(waiter) = state.waiters.remove(&old_key) {
                waiter
                    .current_tier
                    .store(new_tier, std::sync::atomic::Ordering::Release);
                state.waiters.insert((new_tier, old_key.1), waiter);
            }
        }
    }

    async fn acquire(&self, tier: u8, actor: Option<&str>) -> PriorityPermit<'_> {
        let registered = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.available > 0 && state.waiters.is_empty() {
                state.available -= 1;
                state.in_flight += 1;
                if tier >= DISPATCH_TIER_READY {
                    state.tier1_streak = 0;
                }
                None
            } else {
                let seq = state.next_seq;
                state.next_seq = state.next_seq.wrapping_add(1);
                let key = (tier, seq);
                let waiter = Arc::new(PriorityWaiter {
                    actor: actor.map(ToOwned::to_owned),
                    current_tier: std::sync::atomic::AtomicU8::new(tier),
                    notify: tokio::sync::Notify::new(),
                    granted: std::sync::atomic::AtomicBool::new(false),
                    canceled: std::sync::atomic::AtomicBool::new(false),
                });
                state.waiters.insert(key, Arc::clone(&waiter));
                Some((seq, waiter))
            }
        };
        let Some((seq, waiter)) = registered else {
            return PriorityPermit { sem: self };
        };
        let mut guard = PriorityWaiterGuard {
            sem: self,
            seq,
            waiter,
            consumed: false,
        };
        loop {
            let notified = guard.waiter.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if guard
                .waiter
                .granted
                .load(std::sync::atomic::Ordering::Acquire)
            {
                guard.consumed = true;
                return PriorityPermit { sem: self };
            }
            notified.await;
        }
    }
}

struct LocalLlmDispatchGate {
    heavy_dispatch: tokio::sync::Mutex<()>,
    semaphore: PrioritySemaphore,
    startup: tokio::sync::Mutex<()>,
    lifecycle: tokio::sync::RwLock<()>,
}

struct LocalLlmDispatchGuard {
    heavy: Option<tokio::sync::MutexGuard<'static, ()>>,
    _lifecycle: tokio::sync::RwLockReadGuard<'static, ()>,
    _permit: PriorityPermit<'static>,
    endpoint_key: Option<String>,
    model_id: String,
}

impl LocalLlmDispatchGuard {
    fn release_heavy(&mut self) {
        self.heavy = None;
    }
}

static LOCAL_LLM_DISPATCH_GATE: std::sync::OnceLock<LocalLlmDispatchGate> =
    std::sync::OnceLock::new();

static RECENT_HEALTHY_ENDPOINTS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::OnceLock::new();

fn endpoint_recently_probed_healthy(key: &str, max_age: std::time::Duration) -> bool {
    let lock = RECENT_HEALTHY_ENDPOINTS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.get(key).is_some_and(|t| t.elapsed() <= max_age)
}

fn mark_endpoint_probed_healthy(key: String) {
    let lock = RECENT_HEALTHY_ENDPOINTS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 64 {
        guard.clear();
    }
    guard.insert(key, std::time::Instant::now());
}

fn invalidate_endpoint_probed_healthy(prefix: &str) {
    if let Some(lock) = RECENT_HEALTHY_ENDPOINTS.get() {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|k, _| !k.starts_with(prefix));
    }
}

fn resolve_local_endpoint_for_gate(
    cfg: &Config,
    settings: &provider::DirectSettings,
) -> Option<String> {
    settings
        .endpoint_url
        .as_deref()
        .and_then(|u| crate::local_llm::normalize_loopback_endpoint_base(u).ok())
        .or_else(|| {
            cfg.local_llm.as_ref().and_then(|l| {
                let mut norm = l.clone();
                norm.normalize();
                crate::local_llm::normalize_loopback_endpoint_base(&norm.endpoint_base).ok()
            })
        })
}

fn local_llm_is_constrained_gpu(endpoint_base: Option<&str>) -> bool {
    if crate::local_llm::runtime::is_vllm_or_sglang_endpoint(endpoint_base) {
        return false;
    }
    if let Some(state) = crate::local_llm::load_live_server_state() {
        let matches_managed = endpoint_base
            .is_none_or(|target| crate::local_llm::endpoint_matches_managed(&state, target));
        if matches_managed {
            return state.parallel_slots <= 1;
        }
        // External unmanaged endpoint (e.g. Ollama, vLLM, SGLang, LM Studio) batches natively.
        return false;
    }
    if endpoint_base.is_some_and(|ep| {
        !ep.contains(&format!(":{}", crate::local_llm::DEFAULT_LOCAL_LLM_PORT))
    }) {
        return false;
    }
    let hw = crate::local_llm::LocalHardwareProfile::detect_cached();
    if hw.has_gpu() && hw.total_vram_gb >= 14.5 {
        return false;
    }
    !(hw.physical_cores >= 8 && hw.ram_available_gb >= 12.0)
}

fn desired_local_llm_permits(endpoint_base: Option<&str>) -> usize {
    if crate::local_llm::runtime::is_vllm_or_sglang_endpoint(endpoint_base) {
        // Give external continuous-batching servers (vLLM / SGLang) queueing headroom
        // so the next persona's request is prefetched/queued with zero inter-turn gap.
        return 10;
    }
    if let Some(state) = crate::local_llm::load_live_server_state() {
        let matches_managed = endpoint_base
            .is_none_or(|target| crate::local_llm::endpoint_matches_managed(&state, target));
        if matches_managed {
            if state.parallel_slots >= 1 {
                let slots = state.parallel_slots as usize;
                // Managed local_llm runs llama-server (`--cont-batching`): grant +1
                // queueing headroom when multi-slot (>= 2), keeping 1-slot setups
                // conservative so queued HTTP requests never time out waiting.
                return if slots >= 2 {
                    (slots + 1).clamp(2, 16)
                } else {
                    1
                };
            }
        } else {
            return 4;
        }
    } else if endpoint_base.is_some_and(|ep| {
        !ep.contains(&format!(":{}", crate::local_llm::DEFAULT_LOCAL_LLM_PORT))
    }) {
        return 4;
    }
    let hw = crate::local_llm::LocalHardwareProfile::detect_cached();
    let base = if hw.has_gpu() && hw.total_vram_gb >= 45.0 {
        8
    } else if hw.has_gpu() && hw.total_vram_gb >= 20.0 {
        4
    } else if hw.has_gpu() && hw.total_vram_gb >= 14.5 {
        2
    } else if hw.physical_cores >= 8 && hw.ram_available_gb >= 12.0 {
        2
    } else {
        1
    };
    if base >= 2 {
        (base + 1).clamp(2, 16)
    } else {
        1
    }
}

impl LocalLlmDispatchGate {
    fn global(endpoint_base: Option<&str>) -> &'static Self {
        LOCAL_LLM_DISPATCH_GATE.get_or_init(|| {
            let permits = desired_local_llm_permits(endpoint_base);
            Self {
                heavy_dispatch: tokio::sync::Mutex::new(()),
                semaphore: PrioritySemaphore::new(permits),
                startup: tokio::sync::Mutex::new(()),
                lifecycle: tokio::sync::RwLock::new(()),
            }
        })
    }

    fn sync_permits(&self, desired: usize) {
        self.semaphore.sync_permits(desired);
    }
}

async fn local_llm_needs_start(
    cfg: &Config,
    settings: &provider::DirectSettings,
) -> Result<bool> {
    if settings.mode != provider::AccessMode::LocalLlm {
        return Ok(false);
    }
    let Some(local) = &cfg.local_llm else {
        return Ok(false);
    };
    if cfg.auth_route.is_some()
        || cfg.platform_key_file.is_some()
        || cfg.openrouter_key_file.is_some()
        || cfg.anthropic_key_file.is_some()
        || cfg.gemini_key_file.is_some()
        || cfg.remote_endpoint.is_some()
        || cfg.colab_cli.is_some()
    {
        return Err(failure(
            "The saved Local LLM configuration does not match this provider configuration",
        ));
    }
    let mut local_norm = local.clone();
    local_norm.normalize();
    let base = crate::local_llm::normalize_loopback_endpoint_base(&local_norm.endpoint_base)
        .map_err(failure)?;
    let probe_cache_key = format!("local:{base}:{}", settings.model);
    if endpoint_recently_probed_healthy(&probe_cache_key, ENDPOINT_HEALTH_PROBE_TTL) {
        return Ok(false);
    }
    let status = crate::local_llm::probe_server(&base).await;
    let needs = !status.healthy
        || (status.managed && status.state.as_ref().is_some_and(|s| !s.auth_enabled))
        || (status.managed && status.active_model.as_deref() != Some(settings.model.as_str()));
    if !needs {
        mark_endpoint_probed_healthy(probe_cache_key);
    }
    Ok(needs)
}

fn is_transient_sqlite_busy(err: &super::Error) -> bool {
    err.downcast_ref::<rusqlite::Error>().is_some_and(|sql_err| {
        matches!(
            sql_err,
            rusqlite::Error::SqliteFailure(inner, _)
                if matches!(
                    inner.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    })
}

#[derive(Clone, Copy)]
enum DispatchWaitCancel<'a> {
    StoppedOnly,
    PrePrepare { session: Option<&'a str> },
}

#[derive(Clone)]
struct CachedWorkspaceStopState {
    refreshed_at: std::time::Instant,
    global_stopped: bool,
    admission_paused: bool,
    dissolved_works: std::collections::HashSet<String>,
    stopped_works: std::collections::HashSet<String>,
    stopped_personas: std::collections::HashSet<String>,
    finish_sessions: std::collections::HashSet<String>,
    global_control_rev: i64,
    work_control_revs: std::collections::HashMap<String, i64>,
    persona_control_revs: std::collections::HashMap<String, i64>,
}

impl CachedWorkspaceStopState {
    fn is_stopped(&self, work: &str, actor: &str) -> bool {
        self.global_stopped
            || self.dissolved_works.contains(work)
            || self.stopped_works.contains(work)
            || self.stopped_personas.contains(actor)
    }

    fn control_versions_changed(
        &self,
        work: &str,
        actor: &str,
        anchor: &DecisionFreshnessAnchor,
    ) -> bool {
        match anchor.expected_control_revs {
            Some(expected) => {
                self.global_control_rev != expected.global
                    || self.work_control_revs.get(work).copied().unwrap_or(0) != expected.work
                    || self.persona_control_revs.get(actor).copied().unwrap_or(0)
                        != expected.persona
            }
            None => anchor.control_versions.is_object(),
        }
    }

    fn matches_cancel(&self, work: &str, actor: &str, policy: DispatchWaitCancel<'_>) -> bool {
        if self.is_stopped(work, actor) {
            return true;
        }
        match policy {
            DispatchWaitCancel::StoppedOnly => false,
            DispatchWaitCancel::PrePrepare { session } => {
                self.admission_paused
                    || session.is_some_and(|s| self.finish_sessions.contains(s))
            }
        }
    }
}

struct WorkspaceControlCache {
    state: std::sync::Mutex<Option<CachedWorkspaceStopState>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl WorkspaceControlCache {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }
}

static WORKSPACE_CONTROL_CACHES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<WorkspaceControlCache>>>,
> = std::sync::OnceLock::new();

fn workspace_control_cache(root: &Path) -> Arc<WorkspaceControlCache> {
    let map = WORKSPACE_CONTROL_CACHES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(root) {
            return Arc::clone(existing);
        }
    }
    let key = canonical_state_root(root);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Arc::clone(existing);
    }
    if guard.len() > 64 {
        guard.retain(|_, v| Arc::strong_count(v) > 1);
    }
    let entry = Arc::new(WorkspaceControlCache::new());
    guard.insert(key, Arc::clone(&entry));
    entry
}

fn snapshot_workspace_controls(db: &rusqlite::Connection) -> Result<CachedWorkspaceStopState> {
    let mut global_stopped = false;
    let mut admission_paused = false;
    let mut stopped_works = std::collections::HashSet::new();
    let mut stopped_personas = std::collections::HashSet::new();
    let mut global_control_rev = 0_i64;
    let mut work_control_revs = std::collections::HashMap::new();
    let mut persona_control_revs = std::collections::HashMap::new();
    {
        let mut stmt = db.prepare_cached("SELECT scope, state, revision FROM controls")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let scope: String = row.get(0)?;
            let state: String = row.get(1)?;
            let revision: i64 = row.get(2)?;
            let stopped = state != "running";
            if scope == "global" {
                global_stopped = stopped;
                global_control_rev = revision;
            } else if scope == "admission" {
                admission_paused = stopped;
            } else if let Some(work_id) = scope.strip_prefix("work:") {
                if revision != 0 {
                    work_control_revs.insert(work_id.to_owned(), revision);
                }
                if stopped {
                    stopped_works.insert(work_id.to_owned());
                }
            } else if let Some(persona_id) = scope.strip_prefix("persona:") {
                if revision != 0 {
                    persona_control_revs.insert(persona_id.to_owned(), revision);
                }
                if stopped {
                    stopped_personas.insert(persona_id.to_owned());
                }
            }
        }
    }
    let mut dissolved_works = std::collections::HashSet::new();
    {
        let mut stmt = db.prepare_cached(
            "SELECT h.id FROM heads h JOIN objects o ON o.digest = h.digest
             WHERE h.kind = 'work'
               AND json_valid(CAST(o.bytes AS TEXT))
               AND json_extract(CAST(o.bytes AS TEXT), '$.phase') = 'dissolved'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            dissolved_works.insert(row.get::<_, String>(0)?);
        }
    }
    let mut finish_sessions = std::collections::HashSet::new();
    {
        let mut stmt = db.prepare_cached("SELECT id FROM heads WHERE kind = 'run_finish'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            finish_sessions.insert(row.get::<_, String>(0)?);
        }
    }
    Ok(CachedWorkspaceStopState {
        refreshed_at: std::time::Instant::now(),
        global_stopped,
        admission_paused,
        dissolved_works,
        stopped_works,
        stopped_personas,
        finish_sessions,
        global_control_rev,
        work_control_revs,
        persona_control_revs,
    })
}

fn update_workspace_control_cache(root: &Path, snapshot: CachedWorkspaceStopState) {
    let cache = workspace_control_cache(root);
    let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(snapshot);
}

fn invalidate_workspace_control_cache(root: &Path) {
    let cache = workspace_control_cache(root);
    let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

pub(crate) fn notify_control_change(root: &Path) {
    invalidate_workspace_control_cache(root);
    notify_workspace_wakeup(root);
}

async fn wait_shutdown_signal(rx: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    match rx {
        Some(rx) => {
            if *rx.borrow_and_update() {
                return;
            }
            loop {
                if rx.changed().await.is_err() || *rx.borrow_and_update() {
                    return;
                }
            }
        }
        None => std::future::pending::<()>().await,
    }
}

async fn cached_workspace_controls(root: &Path) -> Option<CachedWorkspaceStopState> {
    let cache = workspace_control_cache(root);
    {
        let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            if cached.refreshed_at.elapsed() < CONTROL_STOP_CACHE_TTL {
                return Some(cached.clone());
            }
        }
    }
    // Singleflight refresh per workspace so concurrent waiting/streaming personas
    // share one inspection read per TTL instead of issuing 20x duplicate SQL queries.
    let _refresh_guard = cache.refresh_lock.lock().await;
    {
        let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            if cached.refreshed_at.elapsed() < CONTROL_STOP_CACHE_TTL {
                return Some(cached.clone());
            }
        }
    }
    let root_owned = root.to_path_buf();
    let refreshed = tokio::task::spawn_blocking(move || {
        for attempt in 0..3 {
            match store::open_inspection(&root_owned)
                .and_then(|db| snapshot_workspace_controls(&db))
            {
                Ok(snapshot) => return Ok(Some(snapshot)),
                Err(ref err) if is_transient_sqlite_busy(err) => {
                    if attempt < 2 {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                        continue;
                    }
                    // Transient SQLite lock contention is NOT an operator stop command.
                    return Ok(None);
                }
                Err(_) => return Err(()),
            }
        }
        Ok(None)
    })
    .await;
    match refreshed {
        Ok(Ok(Some(snapshot))) => {
            let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(snapshot.clone());
            Some(snapshot)
        }
        Ok(Ok(None)) => {
            // Busy: fall back to last known cached stop status (or None if none).
            let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        }
        Ok(Err(())) => None,
        Err(_) => None,
    }
}

async fn dispatch_wait_canceled_async(
    root: &Path,
    work: &str,
    actor: &str,
    policy: DispatchWaitCancel<'_>,
) -> bool {
    if crate::process_control::signal().is_some() {
        return true;
    }
    cached_workspace_controls(root)
        .await
        .is_some_and(|c| c.matches_cancel(work, actor, policy))
}

async fn control_stopped_async(root: &Path, work: &str, actor: &str) -> bool {
    dispatch_wait_canceled_async(root, work, actor, DispatchWaitCancel::StoppedOnly).await
}

#[allow(clippy::too_many_arguments)]
async fn acquire_local_llm_guard_base(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    urgency_tier: u8,
    cancel_policy: DispatchWaitCancel<'_>,
    mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<LocalLlmDispatchGuard> {
    if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
        || dispatch_wait_canceled_async(root, work, actor, cancel_policy).await
    {
        return Err(Box::new(InvocationCanceled(
            "control stopped before provider dispatch".into(),
        )));
    }
    let endpoint_for_init = resolve_local_endpoint_for_gate(cfg, settings);
    let ep_for_guard = endpoint_for_init.clone();
    let gate = tokio::task::spawn_blocking(move || {
        let ep = endpoint_for_init.as_deref();
        let gate = LocalLlmDispatchGate::global(ep);
        gate.sync_permits(desired_local_llm_permits(ep));
        gate
    })
    .await
    .map_err(|e| failure(format!("local LLM semaphore init failed: {e}")))?;

    // Strict lock ordering: semaphore -> startup -> lifecycle -> heavy_dispatch.
    let acquire = gate.semaphore.acquire(urgency_tier, Some(actor));
    tokio::pin!(acquire);
    let permit = loop {
        tokio::select! {
            p = &mut acquire => break p,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };

    let read_fut = gate.lifecycle.read();
    tokio::pin!(read_fut);
    let read_guard = loop {
        tokio::select! {
            g = &mut read_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };

    let needs_start = {
        let probe_fut = local_llm_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => break res?,
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(Box::new(InvocationCanceled(
                            "control stopped before provider dispatch".into(),
                        )));
                    }
                }
            }
        }
    };
    if !needs_start {
        return Ok(LocalLlmDispatchGuard {
            heavy: None,
            _lifecycle: read_guard,
            _permit: permit,
            endpoint_key: ep_for_guard,
            model_id: settings.model.clone(),
        });
    }

    // Serialize cold-start/model-switch attempts behind `startup` so concurrent
    // callers never queue on `lifecycle.write()` and serialize 60-150s inference
    // turns behind a downgraded write lock.
    drop(read_guard);
    let startup_fut = gate.startup.lock();
    tokio::pin!(startup_fut);
    let startup_guard = loop {
        tokio::select! {
            g = &mut startup_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };

    let still_needs_start = {
        let probe_fut = local_llm_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => break res?,
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(Box::new(InvocationCanceled(
                            "control stopped before provider dispatch".into(),
                        )));
                    }
                }
            }
        }
    };
    if !still_needs_start {
        let read_guard = gate.lifecycle.read().await;
        drop(startup_guard);
        return Ok(LocalLlmDispatchGuard {
            heavy: None,
            _lifecycle: read_guard,
            _permit: permit,
            endpoint_key: ep_for_guard,
            model_id: settings.model.clone(),
        });
    }

    // Drain all in-flight local streams via the exclusive lifecycle lock before
    // starting or switching llama-server so concurrent personas are never killed mid-stream.
    let write_fut = gate.lifecycle.write();
    tokio::pin!(write_fut);
    let write_guard = loop {
        tokio::select! {
            g = &mut write_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };

    invalidate_endpoint_probed_healthy("local:");
    ensure_local_llm_ready(
        root,
        work,
        actor,
        invocation,
        cfg,
        settings,
        cancel_policy,
        shutdown_rx.clone(),
    )
    .await?;

    let ep_after = resolve_local_endpoint_for_gate(cfg, settings);
    let _ = tokio::task::spawn_blocking(move || {
        gate.sync_permits(desired_local_llm_permits(ep_after.as_deref()));
    })
    .await;

    // Drop write_guard before re-acquiring read_guard while still holding
    // startup_guard (so no other writer can queue on lifecycle), then release startup_guard.
    drop(write_guard);
    let read_guard = gate.lifecycle.read().await;
    drop(startup_guard);

    Ok(LocalLlmDispatchGuard {
        heavy: None,
        _lifecycle: read_guard,
        _permit: permit,
        endpoint_key: ep_for_guard,
        model_id: settings.model.clone(),
    })
}

async fn attach_local_llm_heavy_guard(
    guard: &mut LocalLlmDispatchGuard,
    root: &Path,
    work: &str,
    actor: &str,
    cfg: &Config,
    settings: &provider::DirectSettings,
    prompt_bytes: usize,
) -> Result<()> {
    if guard.heavy.is_some() || prompt_bytes < CONSTRAINED_GPU_HEAVY_PROMPT_BYTES {
        return Ok(());
    }
    let ep = resolve_local_endpoint_for_gate(cfg, settings);
    let (gate, needs_heavy) = tokio::task::spawn_blocking(move || {
        let ep_ref = ep.as_deref();
        let gate = LocalLlmDispatchGate::global(ep_ref);
        (gate, local_llm_is_constrained_gpu(ep_ref))
    })
    .await
    .map_err(|e| failure(format!("local LLM heavy gate init failed: {e}")))?;
    if !needs_heavy {
        return Ok(());
    }
    let heavy_fut = gate.heavy_dispatch.lock();
    tokio::pin!(heavy_fut);
    let heavy_guard = loop {
        tokio::select! {
            g = &mut heavy_fut => break g,
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(Box::new(InvocationCanceled(
                        "control stopped before provider dispatch".into(),
                    )));
                }
            }
        }
    };
    guard.heavy = Some(heavy_guard);
    Ok(())
}

struct CancelBridgeGuard(Arc<std::sync::atomic::AtomicBool>);
impl Drop for CancelBridgeGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
async fn ensure_local_llm_ready(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    cancel_policy: DispatchWaitCancel<'_>,
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    if settings.mode != provider::AccessMode::LocalLlm {
        return Ok(());
    }
    let Some(local) = &cfg.local_llm else {
        return Ok(());
    };
    if cfg.auth_route.is_some()
        || cfg.platform_key_file.is_some()
        || cfg.openrouter_key_file.is_some()
        || cfg.anthropic_key_file.is_some()
        || cfg.gemini_key_file.is_some()
        || cfg.remote_endpoint.is_some()
        || cfg.colab_cli.is_some()
    {
        return Err(failure(
            "The saved Local LLM configuration does not match this provider configuration",
        ));
    }
    let mut local_norm = local.clone();
    local_norm.normalize();
    let base = crate::local_llm::normalize_loopback_endpoint_base(&local_norm.endpoint_base)
        .map_err(failure)?;
    let status = crate::local_llm::probe_server(&base).await;
    let needs_start = !status.healthy
        || (status.managed && status.state.as_ref().is_some_and(|s| !s.auth_enabled))
        || (status.managed && status.active_model.as_deref() != Some(settings.model.as_str()));
    if !needs_start {
        return Ok(());
    }
    let (Some(hf_repo), Some(hf_file)) = (
        local_norm
            .hf_repo
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        local_norm
            .hf_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) else {
        return Ok(());
    };
    let spec = crate::local_llm::find_curated_model(&settings.model)
        .filter(|s| s.hf_repo == hf_repo && s.hf_file == hf_file)
        .unwrap_or_else(|| {
            crate::local_llm::LocalModelSpec::custom_hf(
                Some(&settings.model),
                hf_repo,
                hf_file,
                "Configured workspace local model",
            )
        });
    let port = url::Url::parse(&base)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(crate::local_llm::DEFAULT_LOCAL_LLM_PORT);
    let hw = tokio::task::spawn_blocking(crate::local_llm::LocalHardwareProfile::detect_cached)
        .await
        .map_err(|e| failure(format!("hardware detection failed: {e}")))?;
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _done_guard = CancelBridgeGuard(done.clone());
    let cancel_watch = cancel.clone();
    let done_watch = done.clone();
    let watch_root = root.to_owned();
    let watch_work = work.to_owned();
    let watch_actor = actor.to_owned();
    let watch_pre_prepare = matches!(cancel_policy, DispatchWaitCancel::PrePrepare { .. });
    let watch_session = match cancel_policy {
        DispatchWaitCancel::PrePrepare { session } => session.map(str::to_owned),
        DispatchWaitCancel::StoppedOnly => None,
    };
    let watch_shutdown = shutdown_rx;
    let watcher = tokio::task::spawn_blocking(move || {
        let watch_store = Store::open(&watch_root).ok();
        while !done_watch.load(std::sync::atomic::Ordering::Acquire) {
            if crate::process_control::signal().is_some()
                || watch_shutdown.as_ref().is_some_and(|rx| *rx.borrow())
                || watch_store.as_ref().is_some_and(|s| {
                    control_observation(s, &watch_work, &watch_actor).is_some()
                        || (watch_pre_prepare
                            && (admission_paused(&s.db).unwrap_or(false)
                                || super::live::finish_requested(&s.db, watch_session.as_deref())
                                    .unwrap_or(false)))
                })
            {
                cancel_watch.store(true, std::sync::atomic::Ordering::Release);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    let result = crate::local_llm::ensure_model_running(
        &spec,
        &hw,
        port,
        &|p| {
            let mut payload = json!({
                "event": "local_llm_setup",
                "actor": actor,
                "phase": p.phase,
                "message": sanitize_user_facing_error(&p.message),
            });
            if let Some(inv) = invocation {
                payload["invocation"] = json!(inv);
            }
            emit_runner_jsonl(payload);
        },
        Some(cancel.clone()),
    )
    .await;
    done.store(true, std::sync::atomic::Ordering::Release);
    let _ = watcher.await;
    if let Err(err_msg) = result {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Box::new(InvocationCanceled(err_msg)));
        }
        return Err(failure(err_msg));
    }
    Ok(())
}

struct ColabCliDispatchGate {
    heavy_dispatch: tokio::sync::Mutex<()>,
    semaphore: PrioritySemaphore,
    startup: tokio::sync::Mutex<()>,
    lifecycle: tokio::sync::RwLock<()>,
}

struct ColabCliDispatchGuard {
    heavy: Option<tokio::sync::MutexGuard<'static, ()>>,
    _lifecycle: tokio::sync::RwLockReadGuard<'static, ()>,
    _permit: PriorityPermit<'static>,
    target_key: Option<(String, String)>,
}

impl ColabCliDispatchGuard {
    fn release_heavy(&mut self) {
        self.heavy = None;
    }
}

enum PreDispatchGuard {
    None,
    LocalLlm(LocalLlmDispatchGuard),
    ColabCli(ColabCliDispatchGuard),
}

impl PreDispatchGuard {
    fn matches(&self, cfg: &Config, settings: &provider::DirectSettings) -> bool {
        match self {
            Self::None => !matches!(
                settings.mode,
                provider::AccessMode::LocalLlm | provider::AccessMode::ColabCli
            ),
            Self::LocalLlm(g) => {
                settings.mode == provider::AccessMode::LocalLlm
                    && g.model_id == settings.model
                    && g.endpoint_key == resolve_local_endpoint_for_gate(cfg, settings)
            }
            Self::ColabCli(g) => {
                if settings.mode != provider::AccessMode::ColabCli {
                    return false;
                }
                let cur_key = resolve_colab_target(cfg, settings)
                    .ok()
                    .flatten()
                    .map(|(base, req)| (base, req.model_id));
                g.target_key == cur_key
            }
        }
    }
}

static COLAB_CLI_DISPATCH_GATE: std::sync::OnceLock<ColabCliDispatchGate> =
    std::sync::OnceLock::new();

fn colab_is_constrained_gpu(colab: Option<&crate::colab_cli::WorkspaceColabConfig>) -> bool {
    if let Some(state) = crate::colab_cli::runtime::load_live_colab_state() {
        let matches_endpoint = colab.is_none_or(|c| {
            let mut norm = c.clone();
            norm.normalize();
            crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base)
                .ok()
                .is_some_and(|base| {
                    crate::colab_cli::runtime::endpoint_matches_managed(&state, &base)
                })
        });
        if matches_endpoint {
            if state.accelerator.is_cpu() || state.parallel_slots <= 1 {
                return true;
            }
            // Any live multi-slot GPU/TPU server (vLLM, SGLang, or multi-slot llama-server)
            // handles concurrent personas natively without client-side heavy-prompt mutexing.
            return false;
        }
    }
    if let Some(cfg) = colab {
        if cfg.accelerator.is_cpu() {
            return true;
        }
        if cfg.engine.is_vllm_or_sglang()
            || (cfg.engine == crate::colab_cli::ColabServingEngine::Auto
                && (cfg.accelerator.is_tpu() || cfg.accelerator.is_gpu()))
        {
            return false;
        }
        return cfg.accelerator.usable_accelerator_memory_gb(cfg.high_mem) < 14.5;
    }
    true
}

fn default_colab_accelerator_permits(
    accelerator: crate::colab_cli::ColabAccelerator,
    high_mem: bool,
) -> usize {
    match accelerator {
        crate::colab_cli::ColabAccelerator::TpuV6e1 => 4,
        crate::colab_cli::ColabAccelerator::TpuV5e1 => 2,
        accel if accel.is_gpu() => {
            let vram_gb = accel.accelerator_memory_gb(high_mem);
            if vram_gb >= 64.0 {
                12
            } else if vram_gb >= 36.0 {
                8
            } else if vram_gb >= 20.0 {
                6
            } else if vram_gb >= 14.5 {
                2
            } else {
                1
            }
        }
        _ => 1,
    }
}

fn effective_colab_permits(
    engine: crate::colab_cli::ColabServingEngine,
    parallel_slots: usize,
) -> usize {
    let slots = parallel_slots.max(1);
    if engine.is_vllm_or_sglang() {
        // Keep 1-slot JAX vLLM-TPU at 1 permit so requests don't pile up behind a single sequence slot.
        if slots <= 1 {
            1
        } else {
            (slots + 2).min(slots * 2).clamp(2, 16)
        }
    } else if engine == crate::colab_cli::ColabServingEngine::LlamaServer {
        // Match active permits strictly to llama-server parallel slots so extra requests
        // never queue inside 2-vCPU Colab T4 burning bridge polls and HTTP timeouts.
        slots.clamp(1, 16)
    } else {
        slots.clamp(1, 16)
    }
}

fn desired_colab_cli_permits(colab: Option<&crate::colab_cli::WorkspaceColabConfig>) -> usize {
    if let Some(state) = crate::colab_cli::runtime::load_live_colab_state() {
        let matches_endpoint = colab.is_none_or(|c| {
            let mut norm = c.clone();
            norm.normalize();
            crate::colab_cli::normalize_colab_endpoint_base(&norm.endpoint_base)
                .ok()
                .is_some_and(|base| {
                    crate::colab_cli::runtime::endpoint_matches_managed(&state, &base)
                })
        });
        if matches_endpoint {
            let base_slots = if state.parallel_slots >= 1 {
                state.parallel_slots as usize
            } else {
                default_colab_accelerator_permits(state.accelerator, state.high_mem)
            };
            return effective_colab_permits(state.engine, base_slots);
        }
    }
    if let Some(cfg) = colab {
        let base_slots = default_colab_accelerator_permits(cfg.accelerator, cfg.high_mem);
        let engine = if cfg.engine == crate::colab_cli::ColabServingEngine::Auto
            && cfg.accelerator.is_tpu()
        {
            crate::colab_cli::ColabServingEngine::VllmTpu
        } else {
            cfg.engine
        };
        return effective_colab_permits(engine, base_slots);
    }
    1
}

impl ColabCliDispatchGate {
    fn global(colab: Option<&crate::colab_cli::WorkspaceColabConfig>) -> &'static Self {
        COLAB_CLI_DISPATCH_GATE.get_or_init(|| {
            let permits = desired_colab_cli_permits(colab);
            Self {
                heavy_dispatch: tokio::sync::Mutex::new(()),
                semaphore: PrioritySemaphore::new(permits),
                startup: tokio::sync::Mutex::new(()),
                lifecycle: tokio::sync::RwLock::new(()),
            }
        })
    }

    fn sync_permits(&self, desired: usize) {
        self.semaphore.sync_permits(desired);
    }
}

fn build_colab_start_request(
    colab_norm: &crate::colab_cli::WorkspaceColabConfig,
    port: u16,
    model_id: &str,
    hf_repo: Option<&str>,
) -> crate::colab_cli::runtime::ColabStartRequest {
    crate::colab_cli::runtime::ColabStartRequest {
        model_id: model_id.to_owned(),
        hf_repo: hf_repo
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        hf_file: colab_norm
            .hf_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        accelerator: colab_norm.accelerator,
        high_mem: colab_norm.high_mem,
        engine: colab_norm.engine,
        auth_mode: colab_norm.auth_mode,
        session_name: colab_norm.effective_session_name().to_owned(),
        colab_binary: colab_norm
            .colab_binary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        port,
        auto_stop_on_exit: colab_norm.auto_stop_on_exit,
        allow_low_tier_fallback: colab_norm.allow_low_tier_fallback,
        allow_fallback_model_reselect: false,
    }
}

#[derive(Clone, Debug)]
struct ColabAcceptedFallback {
    endpoint_base: String,
    session_name: String,
    requested_accelerator: crate::colab_cli::ColabAccelerator,
    requested_model_id: String,
    effective_accelerator: crate::colab_cli::ColabAccelerator,
    effective_high_mem: bool,
    effective_engine: crate::colab_cli::ColabServingEngine,
}

static COLAB_ACCEPTED_FALLBACK: std::sync::OnceLock<
    std::sync::Mutex<Option<ColabAcceptedFallback>>,
> = std::sync::OnceLock::new();

fn colab_accepted_fallback() -> &'static std::sync::Mutex<Option<ColabAcceptedFallback>> {
    COLAB_ACCEPTED_FALLBACK.get_or_init(|| std::sync::Mutex::new(None))
}

pub(crate) fn record_colab_accepted_fallback(
    endpoint_base: &str,
    req: &crate::colab_cli::runtime::ColabStartRequest,
    live: &crate::colab_cli::ManagedColabState,
) {
    let mut guard = colab_accepted_fallback()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let req_high_mem = req.high_mem && req.accelerator.supports_high_mem();
    let differed = live.accelerator != req.accelerator
        || live.high_mem != req_high_mem
        || (req.engine != crate::colab_cli::ColabServingEngine::Auto
            && live.engine != req.engine);
    if differed {
        *guard = Some(ColabAcceptedFallback {
            endpoint_base: endpoint_base.to_owned(),
            session_name: req.session_name.clone(),
            requested_accelerator: req.accelerator,
            requested_model_id: req.model_id.clone(),
            effective_accelerator: live.accelerator,
            effective_high_mem: live.high_mem,
            effective_engine: live.engine,
        });
    } else {
        *guard = None;
    }
}

fn colab_fallback_matches(
    state: &crate::colab_cli::ManagedColabState,
    req: &crate::colab_cli::runtime::ColabStartRequest,
    endpoint_base: &str,
) -> bool {
    let guard = colab_accepted_fallback()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(fb) = guard.as_ref() else {
        return false;
    };
    fb.endpoint_base == endpoint_base
        && fb.session_name == req.session_name
        && fb.requested_accelerator == req.accelerator
        && fb.requested_model_id == req.model_id
        && state.accelerator == fb.effective_accelerator
        && state.high_mem == fb.effective_high_mem
        && state.engine == fb.effective_engine
}

fn colab_state_satisfies_request(
    state: &crate::colab_cli::ManagedColabState,
    req: &crate::colab_cli::runtime::ColabStartRequest,
    endpoint_base: &str,
) -> bool {
    if !req.allow_low_tier_fallback
        && req.accelerator.is_high_end()
        && !state.accelerator.is_high_end()
    {
        return false;
    }
    if crate::colab_cli::managed_state_matches_request(state, req) {
        return true;
    }
    // Accept a fallback runtime when this session explicitly recorded that
    // fallback for the exact requested accelerator/model/session/endpoint, OR
    // when a freshly booted detached fallback VM reports running with matching
    // requested accelerator / fallback metadata (strict accelerator policy
    // still rejects low-tier T4/CPU fallbacks above).
    let live_fallback_matches = req.allow_low_tier_fallback
        && state.status.eq_ignore_ascii_case("running")
        && (state.requested_accelerator == Some(req.accelerator)
            || (state
                .fallback_note
                .as_deref()
                .is_some_and(|note| !note.trim().is_empty())
                && state.endpoint_base.trim_end_matches('/') == endpoint_base.trim_end_matches('/')
                && state.model_id.trim().eq_ignore_ascii_case(req.model_id.trim())));
    let accepted_fallback =
        colab_fallback_matches(state, req, endpoint_base) || live_fallback_matches;
    if accepted_fallback {
        let mut fallback_req = req.clone();
        fallback_req.accelerator = state.accelerator;
        fallback_req.high_mem = state.high_mem;
        if req.engine == crate::colab_cli::ColabServingEngine::Auto
            || req.engine.is_tpu_native()
            || (req.engine.is_vllm_or_sglang()
                && !req.engine.supports_accelerator(state.accelerator))
        {
            fallback_req.engine = state.engine;
        }
        return crate::colab_cli::managed_state_matches_request(state, &fallback_req);
    }
    false
}

fn resolve_colab_target(
    cfg: &Config,
    settings: &provider::DirectSettings,
) -> std::result::Result<Option<(String, crate::colab_cli::runtime::ColabStartRequest)>, ColabSetupFailure>
{
    if settings.mode != provider::AccessMode::ColabCli {
        return Ok(None);
    }
    let Some(colab) = &cfg.colab_cli else {
        return Ok(None);
    };
    if cfg.auth_route.is_some()
        || cfg.platform_key_file.is_some()
        || cfg.openrouter_key_file.is_some()
        || cfg.anthropic_key_file.is_some()
        || cfg.gemini_key_file.is_some()
        || cfg.remote_endpoint.is_some()
        || cfg.local_llm.is_some()
    {
        return Err(ColabSetupFailure::plain(
            "The saved Google Colab CLI configuration does not match this provider configuration",
        ));
    }
    let mut colab_norm = colab.clone();
    colab_norm.normalize();
    let base = crate::colab_cli::normalize_colab_endpoint_base(&colab_norm.endpoint_base)
        .map_err(ColabSetupFailure::plain)?;
    let model_id = settings.model.trim();
    if model_id.is_empty() {
        return Ok(None);
    }
    let hf_repo = colab_norm
        .hf_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let port = url::Url::parse(&base)
        .ok()
        .and_then(|u| u.port_or_known_default())
        .unwrap_or(crate::colab_cli::DEFAULT_COLAB_CLI_PORT);
    let req = build_colab_start_request(&colab_norm, port, model_id, hf_repo);
    Ok(Some((base, req)))
}

async fn colab_cli_needs_start(
    cfg: &Config,
    settings: &provider::DirectSettings,
) -> Result<bool> {
    let Some((base, req)) = resolve_colab_target(cfg, settings)
        .map_err(|e| failure(e.raw_error))?
    else {
        return Ok(false);
    };
    let probe_cache_key = format!("colab:{base}:{}", req.model_id);
    if endpoint_recently_probed_healthy(&probe_cache_key, ENDPOINT_HEALTH_PROBE_TTL) {
        return Ok(false);
    }
    let status = crate::colab_cli::runtime::probe_colab_server(&base).await;
    let needs = !(status.healthy || status.busy_but_alive)
        || status
            .managed_state
            .as_ref()
            .is_some_and(|s| !colab_state_satisfies_request(s, &req, &base));
    if !needs {
        mark_endpoint_probed_healthy(probe_cache_key);
    }
    Ok(needs)
}

const COLAB_PRE_DISPATCH_BACKOFF_SECONDS: &[i64] = &[5, 15, 30, 60, 120];
const MAX_COLAB_PRE_DISPATCH_RETRIES: u64 = 5;
const COLAB_SETUP_COOLDOWN_TRANSIENT: std::time::Duration = std::time::Duration::from_secs(4);
const COLAB_SETUP_COOLDOWN_DEAD_SESSION: std::time::Duration = std::time::Duration::from_secs(29);
const COLAB_SETUP_COOLDOWN_PERMANENT: std::time::Duration = std::time::Duration::from_secs(4);

#[derive(Clone, Debug)]
struct ColabSetupFailureRecord {
    failed_at: std::time::Instant,
    failed_at_unix: u64,
    cooldown: std::time::Duration,
    endpoint_base: String,
    session_name: String,
    accelerator: crate::colab_cli::ColabAccelerator,
    allow_low_tier_fallback: bool,
    model_id: String,
    raw_error: String,
}

static COLAB_SETUP_FAILURE_BREAKER: std::sync::OnceLock<
    std::sync::Mutex<Option<ColabSetupFailureRecord>>,
> = std::sync::OnceLock::new();

struct ColabSetupFailure {
    raw_error: String,
    cooldown_remaining: std::time::Duration,
}

impl ColabSetupFailure {
    fn plain(msg: impl Into<String>) -> Self {
        Self {
            raw_error: msg.into(),
            cooldown_remaining: std::time::Duration::ZERO,
        }
    }
}

fn colab_setup_breaker() -> &'static std::sync::Mutex<Option<ColabSetupFailureRecord>> {
    COLAB_SETUP_FAILURE_BREAKER.get_or_init(|| std::sync::Mutex::new(None))
}

fn clear_colab_setup_failure() {
    let mut guard = colab_setup_breaker()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = None;
}

fn active_colab_setup_failure(
    endpoint_base: &str,
    req: &crate::colab_cli::runtime::ColabStartRequest,
) -> Option<(String, std::time::Duration)> {
    let record = {
        let mut guard = colab_setup_breaker()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let record = guard.as_ref()?;
        if record.failed_at.elapsed() >= record.cooldown {
            *guard = None;
            return None;
        }
        if record.endpoint_base != endpoint_base
            || record.session_name != req.session_name
            || record.accelerator != req.accelerator
            || record.allow_low_tier_fallback != req.allow_low_tier_fallback
            || record.model_id != req.model_id
        {
            // Configuration changed (e.g. switched accelerator from TPU v6e-1 to T4/L4/A100
            // or changed model); clear the stale breaker immediately so recovery proceeds.
            *guard = None;
            return None;
        }
        record.clone()
    };
    // If another process (e.g. Persona Studio UI or CLI) launched a fresh bridge after
    // our failure, clear the breaker immediately so we probe and recover without waiting.
    if let Some(live) = crate::colab_cli::runtime::load_live_colab_state() {
        if live.started_unix > record.failed_at_unix
            && crate::colab_cli::runtime::endpoint_matches_managed(&live, endpoint_base)
            && colab_state_satisfies_request(&live, req, endpoint_base)
        {
            clear_colab_setup_failure();
            return None;
        }
    }
    let elapsed = record.failed_at.elapsed();
    if elapsed >= record.cooldown {
        clear_colab_setup_failure();
        return None;
    }
    Some((
        record.raw_error,
        record.cooldown.saturating_sub(elapsed),
    ))
}

fn record_colab_setup_failure(
    endpoint_base: &str,
    req: &crate::colab_cli::runtime::ColabStartRequest,
    raw_error: &str,
    cooldown: std::time::Duration,
) {
    let failed_at_unix = u64::try_from(now()).unwrap_or(0);
    let mut guard = colab_setup_breaker()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(ColabSetupFailureRecord {
        failed_at: std::time::Instant::now(),
        failed_at_unix,
        cooldown,
        endpoint_base: endpoint_base.to_owned(),
        session_name: req.session_name.clone(),
        accelerator: req.accelerator,
        allow_low_tier_fallback: req.allow_low_tier_fallback,
        model_id: req.model_id.clone(),
        raw_error: raw_error.to_owned(),
    });
}

fn emit_colab_cooldown_event(
    actor: &str,
    invocation: Option<&str>,
    remaining: std::time::Duration,
) {
    let secs = remaining.as_secs().max(1);
    let mut payload = json!({
        "event": "colab_cli_setup",
        "actor": actor,
        "stage": "cooldown",
        "message": format!(
            "Skipping Colab setup during {secs}s failure cooldown after recent setup error"
        ),
        "pct": Value::Null,
        "cooldown_remaining_secs": secs,
    });
    if let Some(inv) = invocation {
        payload["invocation"] = json!(inv);
    }
    emit_runner_jsonl(payload);
}

fn is_colab_setup_cancelled(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("control stopped before provider dispatch")
        || lower.starts_with("cancelled ")
        || lower.starts_with("canceled ")
        || lower.contains("cancelled trying to ")
        || lower.contains("cancelled waiting for colab")
        || lower.contains("cancelled starting ")
        || lower.contains("cancelled verifying ")
}

fn is_colab_heavy_timeout_or_dead_session(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("timed out after ")
        || lower.contains("colab session unavailable")
        || lower.contains("appears to be lost")
        || lower.contains("is no longer active")
        || lower.contains("no active sessions found")
        || (lower.contains("session")
            && lower.contains("not found")
            && !lower.contains("command not found"))
}

fn is_transient_colab_setup_error(msg: &str) -> bool {
    if is_colab_setup_cancelled(msg) {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    let primary_lower = find_log_tail_split(msg)
        .map_or(msg, |(head, _)| head)
        .to_ascii_lowercase();
    // Fail-closed on permanent configuration, auth, quota, invalid-model, and missing-CLI errors.
    let is_alloc_timeout =
        lower.contains("timed out after ") && lower.contains("waiting for google colab to allocate");
    let permanent_anywhere = lower.contains("does not match this provider configuration")
        || lower.contains("cannot be auto-started")
        || lower.contains("invalid google colab cli loopback endpoint")
        || lower.contains("invalid session name")
        || lower.contains("invalid colab session name")
        || lower.contains("colab session name cannot be empty")
        || lower.contains("google colab cli ('colab') was not found")
        || lower.contains("google colab cli (`colab`) not found")
        || lower.contains("could not locate python interpreter")
        || lower.contains("colab cli is missing")
        || lower.contains("missing `colab_cli`")
        || lower.contains("modulenotfounderror")
        || lower.contains("not signed in to google colab")
        || lower.contains("authentication/authorization failed")
        || lower.contains("authentication check failed")
        || lower.contains("authorization was denied")
        || lower.contains("missing required scopes")
        || lower.contains("keyring is locked")
        || lower.contains("no os keyring available")
        || lower.contains("nokeyringerror")
        || lower.contains("no valid default credentials")
        || lower.contains("no valid google application default credentials")
        || lower.contains("defaultcredentialserror")
        || lower.contains("to authorize colab-cli")
        || lower.contains("enter the authorization code")
        || lower.contains("invalid_grant")
        || lower.contains("invalid_token")
        || lower.contains("reauthentication is needed")
        || lower.contains("token has been expired or revoked")
        || lower.contains("google colab rejected the request")
        || lower.contains("backend rejected accelerator")
        || lower.contains("requires colab pro")
        || lower.contains("compute units exhausted")
        || lower.contains("compute_units_exhausted")
        || lower.contains("out of compute units")
        || lower.contains("insufficient compute units")
        || lower.contains("zero compute units")
        || lower.contains("0 compute units")
        || lower.contains("0.00 cu")
        || lower.contains("no compute units remaining")
        || lower.contains("compute unit balance is 0")
        || lower.contains("insufficient credits")
        || lower.contains("insufficient_quota")
        || lower.contains("does not support google colab")
        || lower.contains("no curated gguf model fits")
        || lower.contains("requires a hugging face repository")
        || lower.contains("invalid hugging face")
        || lower.contains("invalid hf ")
        || lower.contains("invalid model")
        || lower.contains("model not found")
        || lower.contains("repository not found")
        || lower.contains("gated repo")
        || lower.contains("gated model")
        || lower.contains("requires hf_token")
        || lower.contains("no gguf files")
        || lower.contains("does not support fp8")
        || (lower.contains("fp8") && lower.contains("not supported"))
        || lower.contains("refusing unsafe file")
        || lower.contains("refusing to write")
        || lower.contains("exceeds maximum size")
        || lower.contains("semaphore closed")
        || lower.contains("semaphore init failed")
        || lower.contains("http 412")
        || lower.contains("toomanyassignments")
        || lower.contains("too many active sessions")
        || (!is_alloc_timeout
            && (lower.contains("terms of service") || lower.contains("terms and conditions")));
    let permanent_primary = primary_lower.contains("401 unauthorized")
        || primary_lower.contains("401 client error")
        || primary_lower.contains("http 401")
        || primary_lower.contains("403 forbidden")
        || primary_lower.contains("403 client error")
        || primary_lower.contains("http 403")
        || primary_lower.contains("404 client error")
        || primary_lower.contains("permission_denied")
        || primary_lower.contains("rejected generated api key")
        || primary_lower.contains("cuda out of memory")
        || primary_lower.contains("out of memory");
    if permanent_anywhere || permanent_primary {
        return false;
    }

    // Transient Colab bridge, gateway 5xx/429/408, WebSocket/session loss, timeout, and network errors.
    lower.contains("/health returned http 502")
        || lower.contains("/health returned http 503")
        || lower.contains("/health returned http 504")
        || lower.contains("/health returned http 500")
        || lower.contains("/health returned http 429")
        || lower.contains("/health returned http 408")
        || lower.contains("/health probe failed")
        || lower.contains("timed out waiting for an available colab kernel slot")
        || lower.contains("timed out waiting for colab loopback bridge")
        || lower.contains("failed launching colab loopback bridge")
        || lower.contains("colab loopback bridge")
        || lower.contains("exited prematurely")
        || lower.contains("exited during readiness check")
        || lower.contains("connection was lost")
        || lower.contains("connection reset")
        || lower.contains("reset by peer")
        || lower.contains("connection refused")
        || lower.contains("connection aborted")
        || lower.contains("connection closed")
        || lower.contains("server disconnected")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("early eof")
        || lower.contains("remotedisconnected")
        || lower.contains("remote inference server unreachable")
        || lower.contains("proxy_error")
        || lower.contains("kernel died")
        || lower.contains("kernel restarted")
        || lower.contains("kernel busy")
        || lower.contains("channel closed")
        || (lower.contains("websocket")
            && (lower.contains("closed")
                || lower.contains("lost")
                || lower.contains("error")
                || lower.contains("timed out")
                || lower.contains("failed")
                || lower.contains("disconnected")))
        || lower.contains("http 502")
        || lower.contains("status 502")
        || lower.contains("502 bad gateway")
        || lower.contains("bad gateway")
        || lower.contains("http 503")
        || lower.contains("status 503")
        || lower.contains("503 service unavailable")
        || lower.contains("service unavailable")
        || lower.contains("temporarily unavailable")
        || lower.contains("http 504")
        || lower.contains("status 504")
        || lower.contains("504 gateway timeout")
        || lower.contains("gateway timeout")
        || lower.contains("http 500")
        || lower.contains("status 500")
        || lower.contains("internal server error")
        || lower.contains("http 429")
        || lower.contains("rate limited")
        || lower.contains("too many requests")
        || lower.contains("http 408")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("readtimeout")
        || lower.contains("connecttimeout")
        || lower.contains("network/dns/tls error")
        || lower.contains("connectionerror")
        || lower.contains("proxyerror")
        || lower.contains("nameresolutionerror")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("colab session unavailable")
        || lower.contains("assignment not found")
        || lower.contains("appears to be lost")
        || lower.contains("is no longer active")
        || lower.contains("no active sessions found")
}

fn extract_colab_http_status(msg: &str) -> Option<u16> {
    let lower = msg.to_ascii_lowercase();
    for code in [502u16, 503, 504, 500, 429, 408] {
        if lower.contains(&format!("http {code}"))
            || lower.contains(&format!("status {code}"))
            || lower.contains(&format!(" {code} "))
        {
            return Some(code);
        }
    }
    if lower.contains("bad gateway") {
        Some(502)
    } else if lower.contains("service unavailable") {
        Some(503)
    } else if lower.contains("gateway timeout") {
        Some(504)
    } else {
        None
    }
}

enum ColabRecoveryOutcome {
    Scheduled,
    Exhausted,
    NotEligible,
}

async fn schedule_colab_pre_dispatch_recovery_async(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    call_id: Option<&str>,
    raw_error: &str,
    cooldown_remaining: std::time::Duration,
    probe: bool,
) -> Result<(ColabRecoveryOutcome, String)> {
    let clean_error = {
        let raw = raw_error.to_owned();
        store
            .run(move |s| Ok(sanitize_user_facing_error_for_db(&s.db, &raw)))
            .await?
    };
    if probe || !is_transient_colab_setup_error(raw_error) {
        return Ok((ColabRecoveryOutcome::NotEligible, clean_error));
    }
    let http_status = extract_colab_http_status(raw_error);
    let min_cooldown_wait = if cooldown_remaining.is_zero() {
        0_i64
    } else {
        i64::try_from(cooldown_remaining.as_millis().saturating_add(999) / 1000)
            .unwrap_or(60)
            .saturating_add(1)
    };
    let work_owned = work.to_owned();
    let actor_owned = actor.to_owned();
    let call_owned = call_id.map(str::to_owned);
    let clean_for_tx = clean_error.clone();
    let scheduled_meta = store
        .retry_busy_tx(move |db| {
            if crate::process_control::signal().is_some()
                || store::stopped(db, &work_owned, &actor_owned)?.is_some()
            {
                return Ok(None);
            }
            let (latest_inv_rowid, cutoff_rowid): (i64, i64) = if let Some(cid) = call_owned.as_deref() {
                let untouched: bool = db.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM invocations
                        WHERE id=?1 AND work=?2 AND actor=?3 AND state='prepared' AND response IS NULL
                     )
                     AND NOT EXISTS(SELECT 1 FROM versions WHERE invocation=?1)
                     AND NOT EXISTS(SELECT 1 FROM outbox WHERE invocation=?1)",
                    params![cid, &work_owned, &actor_owned],
                    |row| row.get(0),
                )?;
                if !untouched {
                    return Ok(None);
                }
                let cur_rowid: i64 = db.query_row(
                    "SELECT COALESCE((SELECT rowid FROM invocations WHERE id=?1), 0)",
                    [cid],
                    |r| r.get(0),
                )?;
                let prev_actor_rowid: i64 = db.query_row(
                    "SELECT COALESCE(MAX(rowid), 0) FROM invocations
                     WHERE actor=?1
                       AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                       AND state NOT GLOB 'probe_*'
                       AND state NOT IN ('abandoned_preparation', 'canceled_response')
                       AND rowid < ?2",
                    params![&actor_owned, cur_rowid],
                    |r| r.get(0),
                )?;
                (cur_rowid, prev_actor_rowid)
            } else {
                let has_inflight: bool = db.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM invocations
                        WHERE actor=?1 AND state IN ('prepared','dispatched','responded')
                     )",
                    [&actor_owned],
                    |r| r.get(0),
                )?;
                if has_inflight {
                    return Ok(None);
                }
                let latest: i64 = db.query_row(
                    "SELECT COALESCE(MAX(rowid), 0) FROM invocations
                     WHERE actor=?1
                       AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                       AND state NOT GLOB 'probe_*'
                       AND state NOT IN ('abandoned_preparation', 'canceled_response')",
                    [&actor_owned],
                    |r| r.get(0),
                )?;
                (latest, latest)
            };

            // Determine prior consecutive & pre-dispatch failure counts from either a
            // standalone pre-prepare event or the previous non-abandoned invocation.
            let (prev_consecutive, prev_pre_dispatch) = {
                let standalone: Option<(i64, String, String)> = db
                    .query_row(
                        "SELECT seq, work, digest FROM events
                         WHERE actor='runtime' AND target=?1
                           AND kind='inference_recovery_scheduled' AND invocation IS NULL
                         ORDER BY seq DESC LIMIT 1",
                        [&actor_owned],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let standalone_counts = match standalone {
                    Some((seq, prev_work, digest)) => {
                        let val: Value = store::object(db, &digest)?;
                        let anchored = val["after_invocation_rowid"].as_i64().unwrap_or(-1);
                        if anchored >= cutoff_rowid {
                            let reset_prev =
                                recovery::operator_reset_seq(db, &prev_work, &actor_owned)?;
                            let reset_cur = if prev_work == work_owned {
                                reset_prev
                            } else {
                                recovery::operator_reset_seq(db, &work_owned, &actor_owned)?
                            };
                            if seq > reset_prev.max(reset_cur) {
                                Some((
                                    val["consecutive_failures"].as_u64().unwrap_or(0),
                                    val["pre_dispatch_failures"].as_u64().unwrap_or(0),
                                ))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                if let Some(counts) = standalone_counts {
                    counts
                } else {
                    let prev_inv: Option<(String, String)> =
                        if let Some(cid) = call_owned.as_deref() {
                            db.query_row(
                                "SELECT id, work FROM invocations
                                 WHERE actor=?1
                                   AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                                   AND state NOT GLOB 'probe_*'
                                   AND state NOT IN ('abandoned_preparation', 'canceled_response')
                                   AND rowid < (SELECT rowid FROM invocations WHERE id=?2)
                                 ORDER BY rowid DESC LIMIT 1",
                                params![&actor_owned, cid],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )
                            .optional()?
                        } else {
                            db.query_row(
                                "SELECT id, work FROM invocations
                                 WHERE actor=?1
                                   AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                                   AND state NOT GLOB 'probe_*'
                                   AND state NOT IN ('abandoned_preparation', 'canceled_response')
                                 ORDER BY rowid DESC LIMIT 1",
                                [&actor_owned],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )
                            .optional()?
                        };
                    match prev_inv {
                        Some((prev_id, prev_work)) => {
                            let previous_recovery: Option<(i64, Value)> = db
                                .query_row(
                                    "SELECT seq, digest FROM events
                                     WHERE invocation=?1 AND kind='inference_recovery_scheduled'
                                     ORDER BY seq DESC LIMIT 1",
                                    [&prev_id],
                                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                                )
                                .optional()?
                                .map(|(seq, digest)| {
                                    Ok::<_, super::Error>((seq, store::object::<Value>(db, &digest)?))
                                })
                                .transpose()?;
                            match previous_recovery {
                                Some((seq, value)) => {
                                    let reset_prev = recovery::operator_reset_seq(
                                        db,
                                        &prev_work,
                                        &actor_owned,
                                    )?;
                                    let reset_cur = if prev_work == work_owned {
                                        reset_prev
                                    } else {
                                        recovery::operator_reset_seq(
                                            db,
                                            &work_owned,
                                            &actor_owned,
                                        )?
                                    };
                                    if seq > reset_prev.max(reset_cur) {
                                        (
                                            value["consecutive_failures"].as_u64().unwrap_or(0),
                                            value["pre_dispatch_failures"].as_u64().unwrap_or(0),
                                        )
                                    } else {
                                        (0, 0)
                                    }
                                }
                                None => (0, 0),
                            }
                        }
                        None => (0, 0),
                    }
                }
            };

            let pre_dispatch_failures = prev_pre_dispatch.saturating_add(1);
            if pre_dispatch_failures > MAX_COLAB_PRE_DISPATCH_RETRIES {
                return Ok(Some(Err(ColabRecoveryOutcome::Exhausted)));
            }
            let consecutive_failures = prev_consecutive.saturating_add(1);
            let idx = usize::try_from(consecutive_failures - 1)
                .unwrap_or(COLAB_PRE_DISPATCH_BACKOFF_SECONDS.len() - 1)
                .min(COLAB_PRE_DISPATCH_BACKOFF_SECONDS.len() - 1);
            let base_delay = COLAB_PRE_DISPATCH_BACKOFF_SECONDS[idx].max(min_cooldown_wait);
            let seed_id = call_owned.as_deref().unwrap_or("pre_prepare");
            let delay_seconds = super::recovery::apply_deterministic_jitter(
                base_delay,
                &actor_owned,
                seed_id,
                consecutive_failures,
            );
            let current_unix = now();
            let not_before_unix = current_unix
                .checked_add(delay_seconds)
                .ok_or_else(|| failure("inference recovery time overflow"))?;

            let receipt = store::put(
                db,
                &json!({
                    "error": clean_for_tx,
                    "dispatch_observation": "Colab bridge setup failed before provider dispatch; fresh inference scheduled after backoff",
                    "http_status": http_status,
                }),
            )?;
            if let Some(cid) = call_owned.as_deref() {
                let changed = db.execute(
                    "UPDATE invocations SET state='provider_failed', receipt=?2, updated=?3
                     WHERE id=?1 AND state='prepared'",
                    params![cid, receipt, current_unix],
                )?;
                if changed != 1 {
                    return Ok(None);
                }
            }
            let mut recovery_body = json!({
                "failed_invocation": call_owned,
                "failed_receipt": format!("object:{receipt}"),
                "cause": "colab_bridge_setup",
                "http_status": http_status,
                "consecutive_failures": consecutive_failures,
                "pre_dispatch_failures": pre_dispatch_failures,
                "max_pre_dispatch_retries": MAX_COLAB_PRE_DISPATCH_RETRIES,
                "delay_seconds": delay_seconds,
                "not_before_unix": not_before_unix,
                "fresh_inference": true,
                "prior_response_adopted": false,
                "external_operations_replayed": false,
                "remote_stop_confirmed": true,
                "remote_effects_and_charges_may_remain": false,
                "meaning": "A transient Google Colab bridge or runtime setup failure occurred before provider dispatch and adopted no state or operations. Fresh inference may be scheduled after this time using current state and selected context. All controls, explicit stops and current authority still apply."
            });
            if call_owned.is_none() {
                recovery_body["after_invocation_rowid"] = json!(latest_inv_rowid);
            }
            store::event(
                db,
                &work_owned,
                "runtime",
                &actor_owned,
                "inference_recovery_scheduled",
                &recovery_body,
                call_owned.as_deref(),
            )?;
            store::event(
                db,
                &work_owned,
                "runtime",
                &actor_owned,
                "provider_failure",
                &json!({
                    "invocation": call_owned,
                    "error": clean_for_tx,
                    "receipt": format!("object:{receipt}"),
                    "automatic_retry": true,
                    "fresh_inference_scheduled": true,
                    "stage": "colab_pre_dispatch",
                }),
                call_owned.as_deref(),
            )?;
            Ok(Some(Ok((pre_dispatch_failures, delay_seconds, not_before_unix))))
        })
        .await?;

    match scheduled_meta {
        None => Ok((ColabRecoveryOutcome::NotEligible, clean_error)),
        Some(Err(outcome)) => Ok((outcome, clean_error)),
        Some(Ok((pre_dispatch_failures, delay_seconds, not_before_unix))) => {
            let mut payload = json!({
                "event": "colab_cli_setup",
                "actor": actor,
                "stage": "retry_scheduled",
                "message": format!(
                    "Transient Colab setup failure (attempt {pre_dispatch_failures}/{MAX_COLAB_PRE_DISPATCH_RETRIES}); retrying in {delay_seconds}s: {clean_error}"
                ),
                "pct": Value::Null,
                "attempt": pre_dispatch_failures,
                "max_attempts": MAX_COLAB_PRE_DISPATCH_RETRIES,
                "delay_seconds": delay_seconds,
                "not_before_unix": not_before_unix,
            });
            if let Some(cid) = call_id {
                payload["invocation"] = json!(cid);
            }
            emit_runner_jsonl(payload);
            Ok((ColabRecoveryOutcome::Scheduled, clean_error))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn acquire_colab_cli_guard_base(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    urgency_tier: u8,
    cancel_policy: DispatchWaitCancel<'_>,
    mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> std::result::Result<ColabCliDispatchGuard, ColabSetupFailure> {
    if shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
        || dispatch_wait_canceled_async(root, work, actor, cancel_policy).await
    {
        return Err(ColabSetupFailure::plain(
            "control stopped before provider dispatch",
        ));
    }
    let colab_target = resolve_colab_target(cfg, settings)?;
    let target_key = colab_target
        .as_ref()
        .map(|(b, r)| (b.clone(), r.model_id.clone()));
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }
    let colab_cfg = cfg.colab_cli.clone();
    let gate = tokio::task::spawn_blocking(move || {
        let gate = ColabCliDispatchGate::global(colab_cfg.as_ref());
        gate.sync_permits(desired_colab_cli_permits(colab_cfg.as_ref()));
        gate
    })
    .await
    .map_err(|e| {
        ColabSetupFailure::plain(format!("Google Colab CLI semaphore init failed: {e}"))
    })?;

    // Strict lock ordering: semaphore -> startup -> lifecycle -> heavy_dispatch.
    let acquire = gate.semaphore.acquire(urgency_tier, Some(actor));
    tokio::pin!(acquire);
    let permit = loop {
        tokio::select! {
            p = &mut acquire => break p,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(ColabSetupFailure::plain(
                    "control stopped before provider dispatch",
                ));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }

    let read_fut = gate.lifecycle.read();
    tokio::pin!(read_fut);
    let read_guard = loop {
        tokio::select! {
            g = &mut read_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(ColabSetupFailure::plain(
                    "control stopped before provider dispatch",
                ));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }

    let needs_start = {
        let probe_fut = colab_cli_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => {
                    break res.map_err(|e| ColabSetupFailure::plain(e.to_string()))?;
                }
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(ColabSetupFailure::plain(
                        "control stopped before provider dispatch",
                    ));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    if !needs_start {
        clear_colab_setup_failure();
        return Ok(ColabCliDispatchGuard {
            heavy: None,
            _lifecycle: read_guard,
            _permit: permit,
            target_key,
        });
    }

    // Serialize cold-start/recovery behind `startup` so concurrent personas
    // never queue on `lifecycle.write()` and serialize 60-150s inference turns
    // behind a downgraded write guard.
    drop(read_guard);
    let startup_fut = gate.startup.lock();
    tokio::pin!(startup_fut);
    let startup_guard = loop {
        tokio::select! {
            g = &mut startup_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(ColabSetupFailure::plain(
                    "control stopped before provider dispatch",
                ));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }

    let still_needs_start = {
        let probe_fut = colab_cli_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => {
                    break res.map_err(|e| ColabSetupFailure::plain(e.to_string()))?;
                }
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(ColabSetupFailure::plain(
                        "control stopped before provider dispatch",
                    ));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    if !still_needs_start {
        clear_colab_setup_failure();
        let read_guard = gate.lifecycle.read().await;
        drop(startup_guard);
        return Ok(ColabCliDispatchGuard {
            heavy: None,
            _lifecycle: read_guard,
            _permit: permit,
            target_key,
        });
    }

    // Drain all in-flight Colab streams via the exclusive lifecycle lock before
    // starting or switching the remote Colab runtime/bridge so concurrent personas
    // are never killed mid-stream (singleflight recovery gate).
    let write_fut = gate.lifecycle.write();
    tokio::pin!(write_fut);
    let write_guard = loop {
        tokio::select! {
            g = &mut write_fut => break g,
            _ = wait_shutdown_signal(&mut shutdown_rx) => {
                return Err(ColabSetupFailure::plain(
                    "control stopped before provider dispatch",
                ));
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };

    invalidate_endpoint_probed_healthy("colab:");
    ensure_colab_cli_ready(
        root,
        work,
        actor,
        invocation,
        cfg,
        settings,
        cancel_policy,
        shutdown_rx.clone(),
    )
    .await?;
    clear_colab_setup_failure();

    let colab_cfg_after = cfg.colab_cli.clone();
    let _ = tokio::task::spawn_blocking(move || {
        gate.sync_permits(desired_colab_cli_permits(colab_cfg_after.as_ref()));
    })
    .await;

    // Drop write_guard and acquire read_guard while still holding startup_guard
    // so no other writer can queue on lifecycle, then release startup_guard.
    drop(write_guard);
    let read_guard = gate.lifecycle.read().await;
    drop(startup_guard);

    Ok(ColabCliDispatchGuard {
        heavy: None,
        _lifecycle: read_guard,
        _permit: permit,
        target_key,
    })
}

#[allow(clippy::too_many_arguments)]
async fn attach_colab_cli_heavy_guard(
    guard: &mut ColabCliDispatchGuard,
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    prompt_bytes: usize,
) -> std::result::Result<(), ColabSetupFailure> {
    if guard.heavy.is_some() || prompt_bytes < CONSTRAINED_GPU_HEAVY_PROMPT_BYTES {
        return Ok(());
    }
    let colab_target = resolve_colab_target(cfg, settings)?;
    let colab_cfg = cfg.colab_cli.clone();
    let (gate, needs_heavy) = tokio::task::spawn_blocking(move || {
        let gate = ColabCliDispatchGate::global(colab_cfg.as_ref());
        (gate, colab_is_constrained_gpu(colab_cfg.as_ref()))
    })
    .await
    .map_err(|e| {
        ColabSetupFailure::plain(format!("Google Colab CLI heavy gate init failed: {e}"))
    })?;
    if !needs_heavy {
        return Ok(());
    }
    // On constrained single-GPU backends (e.g. T4 16GB), serialize heavy prompts
    // (>= 64 KiB / ~16K+ tokens) during initial prefill so multiple 30K-token
    // prefills never collide and trigger bridge/proxy 502s.
    let heavy_fut = gate.heavy_dispatch.lock();
    tokio::pin!(heavy_fut);
    let heavy_guard = loop {
        tokio::select! {
            g = &mut heavy_fut => break g,
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };
    if let Some((base, req)) = colab_target.as_ref() {
        if let Some((cached_error, remaining)) = active_colab_setup_failure(base, req) {
            emit_colab_cooldown_event(actor, invocation, remaining);
            return Err(ColabSetupFailure {
                raw_error: cached_error,
                cooldown_remaining: remaining,
            });
        }
    }
    guard.heavy = Some(heavy_guard);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn ensure_colab_cli_ready(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    cancel_policy: DispatchWaitCancel<'_>,
    mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> std::result::Result<(), ColabSetupFailure> {
    let Some((base, req)) = resolve_colab_target(cfg, settings)? else {
        return Ok(());
    };
    let parsed_base = url::Url::parse(&base).map_err(|_| {
        ColabSetupFailure::plain(format!(
            "Invalid Google Colab CLI loopback endpoint '{base}'. Use http://127.0.0.1:<port>/v1."
        ))
    })?;
    let port = parsed_base
        .port_or_known_default()
        .unwrap_or(crate::colab_cli::DEFAULT_COLAB_CLI_PORT);
    let host_is_ipv4_loopback = parsed_base.host_str().is_some_and(|h| {
        h.eq_ignore_ascii_case("127.0.0.1") || h.eq_ignore_ascii_case("localhost")
    });
    if !host_is_ipv4_loopback || parsed_base.scheme() != "http" {
        return Err(ColabSetupFailure::plain(format!(
            "Managed Google Colab CLI bridge only binds to IPv4 loopback (http://127.0.0.1:<port>/v1); endpoint '{base}' cannot be auto-started. Configure http://127.0.0.1:{port}/v1 instead."
        )));
    }
    if let Some((cached_error, remaining)) = active_colab_setup_failure(&base, &req) {
        emit_colab_cooldown_event(actor, invocation, remaining);
        return Err(ColabSetupFailure {
            raw_error: cached_error,
            cooldown_remaining: remaining,
        });
    }
    let status = {
        let probe_fut = crate::colab_cli::runtime::probe_colab_server(&base);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                s = &mut probe_fut => break s,
                _ = wait_shutdown_signal(&mut shutdown_rx) => {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if dispatch_wait_canceled_async(root, work, actor, cancel_policy).await {
                        return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    let needs_start = !status.healthy
        || status
            .managed_state
            .as_ref()
            .is_some_and(|s| !colab_state_satisfies_request(s, &req, &base));
    if !needs_start {
        if let Some(live) = status.managed_state.as_ref() {
            record_colab_accepted_fallback(&base, &req, live);
        }
        clear_colab_setup_failure();
        return Ok(());
    }
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _done_guard = CancelBridgeGuard(done.clone());
    let cancel_watch = cancel.clone();
    let done_watch = done.clone();
    let watch_root = root.to_owned();
    let watch_work = work.to_owned();
    let watch_actor = actor.to_owned();
    let watch_pre_prepare = matches!(cancel_policy, DispatchWaitCancel::PrePrepare { .. });
    let watch_session = match cancel_policy {
        DispatchWaitCancel::PrePrepare { session } => session.map(str::to_owned),
        DispatchWaitCancel::StoppedOnly => None,
    };
    let watch_shutdown = shutdown_rx;
    let watcher = tokio::task::spawn_blocking(move || {
        let watch_store = Store::open(&watch_root).ok();
        while !done_watch.load(std::sync::atomic::Ordering::Acquire) {
            if crate::process_control::signal().is_some()
                || watch_shutdown.as_ref().is_some_and(|rx| *rx.borrow())
                || watch_store.as_ref().is_some_and(|s| {
                    control_observation(s, &watch_work, &watch_actor).is_some()
                        || (watch_pre_prepare
                            && (admission_paused(&s.db).unwrap_or(false)
                                || super::live::finish_requested(&s.db, watch_session.as_deref())
                                    .unwrap_or(false)))
                })
            {
                cancel_watch.store(true, std::sync::atomic::Ordering::Release);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    let setup_actor = actor.to_owned();
    let setup_invocation = invocation.map(str::to_owned);
    let setup_started = std::time::Instant::now();
    let result = crate::colab_cli::runtime::ensure_colab_running(
        &req,
        move |p| {
            let mut payload = json!({
                "event": "colab_cli_setup",
                "actor": setup_actor,
                "stage": p.stage,
                "message": sanitize_user_facing_error(&p.message),
                "pct": round_pct_2dp(p.pct),
            });
            if let Some(inv) = setup_invocation.as_deref() {
                payload["invocation"] = json!(inv);
            }
            emit_runner_jsonl(payload);
        },
        cancel.clone(),
    )
    .await;
    done.store(true, std::sync::atomic::Ordering::Release);
    let _ = watcher.await;
    match result {
        Ok(live_state) => {
            clear_colab_setup_failure();
            record_colab_accepted_fallback(&base, &req, &live_state);
            if live_state.accelerator != req.accelerator {
                let mut payload = json!({
                    "event": "colab_cli_setup",
                    "actor": actor,
                    "stage": "fallback_active",
                    "message": format!(
                        "Colab runtime recovered on fallback accelerator {} (requested {})",
                        live_state.accelerator.short_label(live_state.high_mem),
                        req.accelerator.short_label(req.high_mem),
                    ),
                    "pct": round_pct_2dp(Some(1.0)),
                });
                if let Some(inv) = invocation {
                    payload["invocation"] = json!(inv);
                }
                emit_runner_jsonl(payload);
            }
            Ok(())
        }
        Err(raw_error) => {
            let cancelled = cancel.load(std::sync::atomic::Ordering::Acquire)
                || is_colab_setup_cancelled(&raw_error);
            if cancelled {
                let cancel_msg = if is_colab_setup_cancelled(&raw_error) {
                    raw_error
                } else {
                    format!("cancelled waiting for colab: {raw_error}")
                };
                return Err(ColabSetupFailure {
                    raw_error: cancel_msg,
                    cooldown_remaining: std::time::Duration::ZERO,
                });
            }
            let cooldown = if is_colab_heavy_timeout_or_dead_session(&raw_error)
                || setup_started.elapsed() >= std::time::Duration::from_secs(120)
            {
                COLAB_SETUP_COOLDOWN_DEAD_SESSION
            } else if is_transient_colab_setup_error(&raw_error) {
                COLAB_SETUP_COOLDOWN_TRANSIENT
            } else {
                COLAB_SETUP_COOLDOWN_PERMANENT
            };
            record_colab_setup_failure(&base, &req, &raw_error, cooldown);
            Err(ColabSetupFailure {
                raw_error,
                cooldown_remaining: cooldown,
            })
        }
    }
}

type SharedCodexSource = crate::auth::codex_adapter::CodexCredentialSource<
    crate::auth::codex_jsonrpc::AuthOnlyJsonRpc<
        crate::auth::codex_jsonrpc::ProcessJsonRpcPeerFactory,
    >,
>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CodexSourceCacheKey {
    codex_executable: PathBuf,
    host_home: PathBuf,
    codex_home: PathBuf,
    expected_account_sha256: String,
}

/// Serializes cold/expired Codex app-server fetches per route so concurrent
/// personas share a single subprocess refresh and reuse the 45s credential cache.
struct SingleflightCodexSource {
    inner: SharedCodexSource,
    acquire_gate: std::sync::Mutex<()>,
}

impl provider::CredentialSource for SingleflightCodexSource {
    fn load(
        &self,
        reference: &provider::CredentialReference,
        evidence_account: &provider::SecretReference,
    ) -> std::result::Result<provider::CredentialBundle, provider::Failure> {
        let _gate = self.acquire_gate.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.load(reference, evidence_account)
    }

    fn load_ephemeral(
        &self,
        reference: &provider::CredentialReference,
        expected_account_sha256: &str,
    ) -> std::result::Result<provider::CredentialBundle, provider::Failure> {
        let _gate = self.acquire_gate.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.load_ephemeral(reference, expected_account_sha256)
    }
}

static SHARED_CODEX_SOURCES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<CodexSourceCacheKey, Arc<SingleflightCodexSource>>>,
> = std::sync::OnceLock::new();

fn shared_codex_credential_source(
    route: &AuthRoute,
    expected_account_sha256: &str,
) -> Result<Arc<SingleflightCodexSource>> {
    let key = CodexSourceCacheKey {
        codex_executable: route.codex_executable.clone(),
        host_home: route.host_home.clone(),
        codex_home: route.codex_home.clone(),
        expected_account_sha256: expected_account_sha256.to_owned(),
    };
    let cache = SHARED_CODEX_SOURCES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&key) {
            return Ok(Arc::clone(existing));
        }
    }
    let factory = crate::auth::codex_jsonrpc::ProcessJsonRpcPeerFactory::new(
        route.codex_executable.clone(),
        vec!["app-server".into()],
        route.host_home.clone(),
        route.codex_home.clone(),
    );
    let auth = crate::auth::codex_jsonrpc::AuthOnlyJsonRpc::new(factory);
    let source = crate::auth::codex_adapter::CodexCredentialSource::new(
        auth,
        expected_account_sha256.to_owned(),
    )
    .map_err(provider::ProviderError::Rejected)?;
    let wrapped = Arc::new(SingleflightCodexSource {
        inner: source,
        acquire_gate: std::sync::Mutex::new(()),
    });
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 32 {
        guard.clear();
    }
    Ok(Arc::clone(guard.entry(key).or_insert(wrapped)))
}

pub fn connect(
    settings: provider::DirectSettings,
    config: &Config,
) -> Result<provider::DirectProvider> {
    if let Some(colab) = &config.colab_cli {
        if config.auth_route.is_some()
            || config.platform_key_file.is_some()
            || config.openrouter_key_file.is_some()
            || config.anthropic_key_file.is_some()
            || config.gemini_key_file.is_some()
            || config.remote_endpoint.is_some()
            || config.local_llm.is_some()
            || settings.mode != provider::AccessMode::ColabCli
        {
            return Err(failure("The saved Google Colab CLI configuration does not match this provider configuration"));
        }
        let mut colab_norm = colab.clone();
        colab_norm.normalize();
        let endpoint_base =
            crate::colab_cli::normalize_colab_endpoint_base(&colab_norm.endpoint_base)
                .map_err(failure)?;
        return Ok(provider::DirectProvider::new(
            settings,
            Arc::new(provider::ColabCliCredentialSource::new(
                endpoint_base.as_str(),
            )),
            provider::ReqwestTransport::shared()?,
            Arc::new(provider::SystemClock),
        )?);
    }
    if let Some(local) = &config.local_llm {
        if config.auth_route.is_some()
            || config.platform_key_file.is_some()
            || config.openrouter_key_file.is_some()
            || config.anthropic_key_file.is_some()
            || config.gemini_key_file.is_some()
            || config.remote_endpoint.is_some()
            || config.colab_cli.is_some()
            || settings.mode != provider::AccessMode::LocalLlm
        {
            return Err(failure("The saved Local LLM configuration does not match this provider configuration"));
        }
        let mut local_norm = local.clone();
        local_norm.normalize();
        let endpoint_base =
            crate::local_llm::normalize_loopback_endpoint_base(&local_norm.endpoint_base)
                .map_err(failure)?;
        return Ok(provider::DirectProvider::new(
            settings,
            Arc::new(provider::LocalLlmCredentialSource::new(&endpoint_base)),
            provider::ReqwestTransport::shared()?,
            Arc::new(provider::SystemClock),
        )?);
    }
    if let Some(remote) = &config.remote_endpoint {
        if config.auth_route.is_some()
            || config.platform_key_file.is_some()
            || config.openrouter_key_file.is_some()
            || config.anthropic_key_file.is_some()
            || config.gemini_key_file.is_some()
            || config.local_llm.is_some()
            || config.colab_cli.is_some()
            || settings.mode != provider::AccessMode::RemoteEndpoint
        {
            return Err(failure("The saved remote endpoint configuration does not match this provider configuration"));
        }
        let api_key_env = remote
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if remote.key_file.is_some() && api_key_env.is_some() {
            return Err(failure(
                "The saved remote endpoint configuration cannot specify both key_file and api_key_env",
            ));
        }
        let normalized_base =
            crate::provider::capability_probe::normalize_remote_endpoint_base(&remote.endpoint_base)
                .map_err(failure)?;
        if settings.endpoint_url.as_deref() != Some(normalized_base.as_str()) {
            return Err(failure(
                "The saved remote endpoint URL does not match this provider configuration",
            ));
        }
        if let Some(path) = &remote.key_file {
            return Ok(provider::DirectProvider::new(
                settings,
                Arc::new(super::platform_key::FileSource::for_mode(
                    path.clone(),
                    provider::AccessMode::RemoteEndpoint,
                )),
                provider::ReqwestTransport::shared()?,
                Arc::new(provider::SystemClock),
            )?);
        }
        if let Some(env_name) = api_key_env {
            match &settings.credentials {
                provider::CredentialReference::ApiKey { key_env, .. }
                    if key_env.env == env_name => {}
                _ => {
                    return Err(failure(
                        "The saved remote endpoint API key environment variable does not match this provider configuration",
                    ));
                }
            }
            return Ok(provider::DirectProvider::new(
                settings,
                Arc::new(provider::EnvironmentCredentialSource),
                provider::ReqwestTransport::shared()?,
                Arc::new(provider::SystemClock),
            )?);
        }
        return Ok(settings.connect()?);
    }
    if let Some(path) = &config.anthropic_key_file {
        if config.auth_route.is_some()
            || config.platform_key_file.is_some()
            || config.openrouter_key_file.is_some()
            || config.gemini_key_file.is_some()
            || config.remote_endpoint.is_some()
            || config.local_llm.is_some()
            || config.colab_cli.is_some()
            || settings.mode != provider::AccessMode::AnthropicApiKey
        {
            return Err(failure("The saved Anthropic key file does not match this provider configuration"));
        }
        return Ok(provider::DirectProvider::new(
            settings,
            Arc::new(super::platform_key::FileSource::for_mode(
                path.clone(),
                provider::AccessMode::AnthropicApiKey,
            )),
            provider::ReqwestTransport::shared()?,
            Arc::new(provider::SystemClock),
        )?);
    }
    if let Some(path) = &config.gemini_key_file {
        if config.auth_route.is_some()
            || config.platform_key_file.is_some()
            || config.openrouter_key_file.is_some()
            || config.anthropic_key_file.is_some()
            || config.remote_endpoint.is_some()
            || config.local_llm.is_some()
            || config.colab_cli.is_some()
            || settings.mode != provider::AccessMode::GeminiApiKey
        {
            return Err(failure("The saved Gemini key file does not match this provider configuration"));
        }
        return Ok(provider::DirectProvider::new(
            settings,
            Arc::new(super::platform_key::FileSource::for_mode(
                path.clone(),
                provider::AccessMode::GeminiApiKey,
            )),
            provider::ReqwestTransport::shared()?,
            Arc::new(provider::SystemClock),
        )?);
    }
    if let Some(path) = &config.openrouter_key_file {
        if config.auth_route.is_some()
            || config.platform_key_file.is_some()
            || config.anthropic_key_file.is_some()
            || config.gemini_key_file.is_some()
            || config.remote_endpoint.is_some()
            || config.local_llm.is_some()
            || config.colab_cli.is_some()
            || settings.mode != provider::AccessMode::OpenRouterApiKey
        {
            return Err(failure("The saved OpenRouter key file does not match this provider configuration"));
        }
        return Ok(provider::DirectProvider::new(
            settings,
            Arc::new(super::platform_key::FileSource::for_mode(
                path.clone(),
                provider::AccessMode::OpenRouterApiKey,
            )),
            provider::ReqwestTransport::shared()?,
            Arc::new(provider::SystemClock),
        )?);
    }
    if let Some(path) = &config.platform_key_file {
        if config.auth_route.is_some()
            || config.openrouter_key_file.is_some()
            || config.anthropic_key_file.is_some()
            || config.gemini_key_file.is_some()
            || config.remote_endpoint.is_some()
            || config.local_llm.is_some()
            || config.colab_cli.is_some()
            || settings.mode != provider::AccessMode::PlatformApiKey
        {
            return Err(failure("The saved key file does not match this provider configuration"));
        }
        return Ok(provider::DirectProvider::new(
            settings,
            Arc::new(super::platform_key::FileSource::for_mode(
                path.clone(),
                provider::AccessMode::PlatformApiKey,
            )),
            provider::ReqwestTransport::shared()?,
            Arc::new(provider::SystemClock),
        )?);
    }
    if let Some(route) = &config.auth_route {
        if config.platform_key_file.is_some()
            || config.openrouter_key_file.is_some()
            || config.anthropic_key_file.is_some()
            || config.gemini_key_file.is_some()
            || config.remote_endpoint.is_some()
            || config.local_llm.is_some()
            || config.colab_cli.is_some()
            || settings.mode != provider::AccessMode::ChatgptOAuth
        {
            return Err(failure(
                "The saved Codex auth route does not match this provider configuration",
            ));
        }
        let source = shared_codex_credential_source(route, &settings.evidence.account_sha256)?;
        Ok(provider::DirectProvider::new(
            settings,
            source,
            provider::ReqwestTransport::shared()?,
            Arc::new(provider::SystemClock),
        )?)
    } else {
        Ok(settings.connect()?)
    }
}

/// Advisory process lock guards recovery and dispatch ownership, not the whole
/// database. Controls, inspection and user messages remain independently usable.
pub struct RunnerLock {
    file: std::fs::File,
    acquiring_pid: u32,
}
impl RunnerLock {
    pub fn acquire(root: &Path) -> Result<Self> {
        let lock_path = root.join("runner.lock");
        #[cfg(windows)]
        {
            if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
                if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
                    return Err(failure(
                        "runner.lock must be a regular file, not a symlink or reparse point",
                    ));
                }
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        }
        let file = opts.open(&lock_path)?;
        let opened_meta = file.metadata()?;
        #[cfg(windows)]
        {
            if crate::platform::is_reparse_or_symlink(&opened_meta) || !opened_meta.is_file() {
                return Err(failure(
                    "runner.lock must be a regular file, not a symlink or reparse point",
                ));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if !opened_meta.is_file() || opened_meta.nlink() != 1 {
                return Err(failure(
                    "runner.lock must be a regular file with a single link",
                ));
            }
        }
        if !crate::platform::try_lock_exclusive(&file)? {
            return Err(failure(
                "another runner owns this state; inspect or control it instead",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let path_meta = match std::fs::symlink_metadata(&lock_path) {
                Ok(meta) => meta,
                Err(err) => {
                    crate::platform::unlock_file(&file);
                    return Err(err.into());
                }
            };
            if !path_meta.is_file()
                || path_meta.nlink() != 1
                || path_meta.dev() != opened_meta.dev()
                || path_meta.ino() != opened_meta.ino()
            {
                crate::platform::unlock_file(&file);
                return Err(failure(
                    "runner.lock changed concurrently during lock acquisition",
                ));
            }
        }
        #[cfg(windows)]
        {
            let path_meta = match std::fs::symlink_metadata(&lock_path) {
                Ok(meta) => meta,
                Err(err) => {
                    crate::platform::unlock_file(&file);
                    return Err(err.into());
                }
            };
            if crate::platform::is_reparse_or_symlink(&path_meta) || !path_meta.is_file() {
                crate::platform::unlock_file(&file);
                return Err(failure(
                    "runner.lock changed concurrently during lock acquisition",
                ));
            }
        }
        Ok(Self {
            file,
            acquiring_pid: std::process::id(),
        })
    }
}
impl Drop for RunnerLock {
    fn drop(&mut self) {
        if std::process::id() == self.acquiring_pid {
            crate::platform::unlock_file(&self.file);
        }
    }
}

fn config(store: &Store) -> Result<Config> {
    Ok(serde_json::from_value(
        store::required(&store.db, "config", "runtime")?.body,
    )?)
}

fn source_persona(db: &rusqlite::Connection, snapshot: &Snapshot) -> Result<Persona> {
    let reference = format!("persona:{}@{}", snapshot.actor, snapshot.persona_revision);
    Ok(serde_json::from_value(store::exact(db, &reference)?.body)?)
}

fn source_snapshot(db: &rusqlite::Connection, invocation: &str) -> Result<Snapshot> {
    let digest: String = db.query_row("SELECT snapshot FROM invocations WHERE id=?1", [invocation], |r| r.get(0))?;
    store::object(db, &digest)
}
fn control_observation(store: &Store, work: &str, actor: &str) -> Option<Value> {
    if let Some(signal) = crate::process_control::signal() {
        return Some(json!({"signal":signal}));
    }
    for attempt in 0..3 {
        match store::stopped(&store.db, work, actor) {
            Ok(value) => return value,
            Err(ref err) if is_transient_sqlite_busy(err) =>
            {
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(12));
                    continue;
                }
                return None;
            }
            Err(e) => return Some(json!({"control_read_failed":e.to_string()})),
        }
    }
    None
}

fn sqlite_busy_backoff_duration(attempt: usize, min_ms: u64, max_ms: u64) -> std::time::Duration {
    static JITTER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = JITTER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0);
    let mut mix = nanos
        ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (attempt as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    mix ^= mix >> 30;
    mix = mix.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mix ^= mix >> 27;
    let hi = max_ms.max(min_ms);
    let cap = min_ms
        .saturating_mul((attempt as u64).saturating_add(1))
        .min(hi);
    let span = cap.saturating_sub(min_ms).saturating_add(1);
    std::time::Duration::from_millis(min_ms.saturating_add(mix % span))
}

fn retry_busy_store<T>(
    store: &mut Store,
    mut f: impl FnMut(&mut Store) -> Result<T>,
) -> Result<T> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 1..=MAX_ATTEMPTS {
        match f(store) {
            Ok(value) => return Ok(value),
            Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                std::thread::sleep(sqlite_busy_backoff_duration(attempt, 40, 250));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

fn retry_busy_transaction<T>(
    store: &mut Store,
    mut f: impl FnMut(&rusqlite::Transaction<'_>) -> Result<T>,
) -> Result<T> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 1..=MAX_ATTEMPTS {
        match store.transaction(|db| f(db)) {
            Ok(value) => return Ok(value),
            Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                std::thread::sleep(sqlite_busy_backoff_duration(attempt, 40, 250));
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

static WORKSPACE_DB_WRITE_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::OnceLock::new();

fn workspace_db_write_lock(root: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let map = WORKSPACE_DB_WRITE_LOCKS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(root) {
            return Arc::clone(existing);
        }
    }
    let key = canonical_state_root(root);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Arc::clone(existing);
    }
    if guard.len() > 64 {
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    guard.insert(key, Arc::clone(&lock));
    lock
}

/// Owns a `Store` across `.await` points and offloads every blocking SQLite call
/// onto Tokio's blocking pool (`spawn_blocking`). Write transactions serialize
/// in-process via a per-workspace FIFO async mutex before claiming a blocking thread.
pub(super) struct AsyncStore {
    root: PathBuf,
    inner: Option<Store>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

impl AsyncStore {
    async fn open(root: &Path) -> Result<Self> {
        let root_owned = root.to_path_buf();
        let (store, write_lock) = tokio::task::spawn_blocking(move || -> Result<_> {
            let store = Store::open(&root_owned)?;
            let write_lock = workspace_db_write_lock(&store.root);
            Ok((store, write_lock))
        })
        .await
        .map_err(|e| failure(format!("blocking Store::open task failed: {e}")))??;
        let canonical_root = store.root.clone();
        Ok(Self {
            root: canonical_root,
            inner: Some(store),
            write_lock,
        })
    }

    fn take_for_blocking(&mut self) -> Option<Store> {
        self.inner.take()
    }

    fn restore_from_blocking(&mut self, store: Store) {
        self.inner = Some(store);
    }

    async fn ensure_open(&mut self) -> Result<()> {
        if self.inner.is_none() {
            let root_owned = self.root.clone();
            let store = tokio::task::spawn_blocking(move || Store::open(&root_owned))
                .await
                .map_err(|e| failure(format!("blocking Store::open task failed: {e}")))??;
            self.inner = Some(store);
        }
        Ok(())
    }

    /// Run a read-only or mixed `Store` closure on the blocking pool (no write mutex).
    async fn run<T, F>(&mut self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> Result<T> + Send + 'static,
    {
        self.ensure_open().await?;
        let mut store = self.inner.take().expect("ensure_open populated inner");
        let (store, res) = tokio::task::spawn_blocking(move || {
            let res = f(&mut store);
            (store, res)
        })
        .await
        .map_err(|e| failure(format!("blocking store task panicked: {e}")))?;
        self.inner = Some(store);
        res
    }

    /// Retry a read-only or lock-free Phase-1 `Store` operation off the Tokio worker thread.
    async fn retry_busy<T, F>(&mut self, mut f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnMut(&mut Store) -> Result<T> + Send + 'static,
    {
        const MAX_ATTEMPTS: usize = 8;
        for attempt in 1..=MAX_ATTEMPTS {
            self.ensure_open().await?;
            let mut store = self.inner.take().expect("ensure_open populated inner");
            let (store, f_back, res) = tokio::task::spawn_blocking(move || {
                let res = f(&mut store);
                (store, f, res)
            })
            .await
            .map_err(|e| failure(format!("blocking store task panicked: {e}")))?;
            self.inner = Some(store);
            f = f_back;
            match res {
                Ok(value) => return Ok(value),
                Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                    drop(err);
                    tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("MAX_ATTEMPTS >= 1")
    }

    /// Run any `Store` write operation off the Tokio worker thread, FIFO-serialized
    /// in-process via `self.write_lock` (dropped before backoff sleep on transient busy).
    pub(super) async fn retry_busy_write<T, F>(&mut self, mut f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnMut(&mut Store) -> Result<T> + Send + 'static,
    {
        const MAX_ATTEMPTS: usize = 8;
        for attempt in 1..=MAX_ATTEMPTS {
            let res = {
                let write_lock = self.write_lock.clone();
                let _write_guard = write_lock.lock().await;
                self.ensure_open().await?;
                let mut store = self.inner.take().expect("ensure_open populated inner");
                let (store, f_back, res) = tokio::task::spawn_blocking(move || {
                    let res = f(&mut store);
                    (store, f, res)
                })
                .await
                .map_err(|e| failure(format!("blocking write task panicked: {e}")))?;
                self.inner = Some(store);
                f = f_back;
                res
            };
            match res {
                Ok(value) => return Ok(value),
                Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                    drop(err);
                    tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("MAX_ATTEMPTS >= 1")
    }

    /// Run an exclusive `BEGIN IMMEDIATE` write transaction serialized via `retry_busy_write`.
    async fn retry_busy_tx<T, F>(&mut self, mut f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnMut(&rusqlite::Transaction<'_>) -> Result<T> + Send + 'static,
    {
        self.retry_busy_write(move |store| store.transaction(|db| f(db)))
            .await
    }

    /// Like `retry_busy_tx`, carrying caller-owned `state` across retries and returning
    /// it on commit without cloning or requiring `Sync`.
    async fn retry_busy_tx_with<S, T, F>(&mut self, state: S, mut f: F) -> Result<(S, T)>
    where
        S: Send + 'static,
        T: Send + 'static,
        F: FnMut(&rusqlite::Transaction<'_>, &mut S) -> Result<T> + Send + 'static,
    {
        let mut state = Some(state);
        self.retry_busy_write(move |store| {
            let value = store.transaction(|db| {
                f(db, state.as_mut().expect("state retained across retries"))
            })?;
            Ok((state.take().expect("state present on commit"), value))
        })
        .await
    }

    /// Like `retry_busy_tx` for move-only `FnOnce` payloads (such as `PreparedCommit`);
    /// retries `BEGIN IMMEDIATE` safely without panicking if `tx.commit()` returns busy.
    async fn retry_busy_tx_once<T, F>(&mut self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Transaction<'_>) -> Result<T> + Send + 'static,
    {
        const MAX_ATTEMPTS: usize = 8;
        let mut f_opt = Some(f);
        for attempt in 1..=MAX_ATTEMPTS {
            let res = {
                let write_lock = self.write_lock.clone();
                let _write_guard = write_lock.lock().await;
                self.ensure_open().await?;
                let mut store = self.inner.take().expect("ensure_open populated inner");
                let (store, f_back, res) = tokio::task::spawn_blocking(move || {
                    let res = match store
                        .db
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    {
                        Ok(tx) => {
                            let closure = f_opt.take().expect("transaction closure called once");
                            match closure(&tx) {
                                Ok(value) => match tx.commit() {
                                    Ok(()) => Ok(value),
                                    Err(err) => Err(err.into()),
                                },
                                Err(err) => Err(err),
                            }
                        }
                        Err(err) => Err(err.into()),
                    };
                    (store, f_opt, res)
                })
                .await
                .map_err(|e| failure(format!("blocking transaction task panicked: {e}")))?;
                self.inner = Some(store);
                f_opt = f_back;
                res
            };
            match res {
                Ok(value) => return Ok(value),
                Err(err)
                    if is_transient_sqlite_busy(&err)
                        && f_opt.is_some()
                        && attempt < MAX_ATTEMPTS =>
                {
                    drop(err);
                    tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("MAX_ATTEMPTS >= 1")
    }
}

/// Async decision preparation: Phase 1 (disk hashing + `BEGIN DEFERRED` + snapshot chunking)
/// runs in parallel across all personas on `spawn_blocking` with ZERO write lock;
/// Phase 2 (`BEGIN IMMEDIATE`, ~1-3ms) queues cleanly behind `store.write_lock`.
async fn prepare_decision_snapshot_async(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    session: Option<&str>,
) -> Result<Option<Snapshot>> {
    const MAX_PREPARE_OCC_RETRIES: usize = 4;
    for attempt in 0..MAX_PREPARE_OCC_RETRIES {
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let session_owned = session.map(str::to_owned);
        let (mut disk_cache, phase1_opt) = store
            .retry_busy(move |s| {
                let mut cache = super::workspace::open::DiskProbeCache::new();
                let mut admit = |db: &rusqlite::Connection| -> Result<bool> {
                    Ok(crate::process_control::signal().is_none()
                        && !admission_paused(db)?
                        && !super::live::finish_requested(db, session_owned.as_deref())?
                        && store::stopped(db, &work_owned, &actor_owned)?.is_none()
                        && continuation_admissible(db, &work_owned, &actor_owned)?)
                };
                let commit =
                    context::prepare_phase1(s, &work_owned, &actor_owned, &mut admit, &mut cache)?;
                Ok((cache, commit))
            })
            .await?;
        let Some(commit) = phase1_opt else {
            return Ok(None);
        };

        let is_final = attempt + 1 == MAX_PREPARE_OCC_RETRIES;
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let session_owned = session.map(str::to_owned);
        let outcome = store
            .retry_busy_tx_once(move |db| {
                let mut admit = |db: &rusqlite::Connection| -> Result<bool> {
                    Ok(crate::process_control::signal().is_none()
                        && !admission_paused(db)?
                        && !super::live::finish_requested(db, session_owned.as_deref())?
                        && store::stopped(db, &work_owned, &actor_owned)?.is_none()
                        && continuation_admissible(db, &work_owned, &actor_owned)?)
                };
                context::prepare_phase2_commit(
                    db,
                    &work_owned,
                    &actor_owned,
                    &mut admit,
                    commit,
                    is_final,
                    &mut disk_cache,
                )
            })
            .await?;
        match outcome {
            context::Phase2CommitOutcome::Committed(snapshot) => return Ok(Some(snapshot)),
            context::Phase2CommitOutcome::Withheld => return Ok(None),
            context::Phase2CommitOutcome::GuardMismatch => continue,
        }
    }
    unreachable!("final attempt commits or errors")
}

fn retry_invocation_cleanup(
    store: &mut Store,
    call_id: &str,
    target_state: &'static str,
    sql: &str,
) -> Result<()> {
    let mut attempts = 0usize;
    match retry_busy_transaction(store, |db| {
        attempts += 1;
        db.execute(sql, params![call_id, now()])?;
        Ok(())
    }) {
        Ok(()) => Ok(()),
        Err(err) => {
            emit_runner_jsonl(json!({
                "event": "invocation_cleanup_failed",
                "invocation": call_id,
                "target_state": target_state,
                "attempts": attempts,
                "error": sanitize_user_facing_error(&err.to_string()),
            }));
            Err(err)
        }
    }
}

async fn retry_invocation_cleanup_async(
    store: &mut AsyncStore,
    call_id: &str,
    target_state: &'static str,
    sql: &'static str,
) -> Result<()> {
    let call_owned = call_id.to_owned();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_tx = Arc::clone(&attempts);
    match store
        .retry_busy_tx(move |db| {
            attempts_tx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            db.execute(sql, params![&call_owned, now()])?;
            Ok(())
        })
        .await
    {
        Ok(()) => Ok(()),
        Err(err) => {
            emit_runner_jsonl(json!({
                "event": "invocation_cleanup_failed",
                "invocation": call_id,
                "target_state": target_state,
                "attempts": attempts.load(std::sync::atomic::Ordering::Relaxed),
                "error": sanitize_user_facing_error(&err.to_string()),
            }));
            Err(err)
        }
    }
}

async fn remove_live_progress_async(root: &Path, call_id: &str) {
    let root = root.to_path_buf();
    let call = call_id.to_owned();
    let _ = tokio::task::spawn_blocking(move || super::live::remove(&root, &call)).await;
}

async fn remove_live_progress_batch_async(root: &Path, calls: Vec<String>) {
    if calls.is_empty() {
        return;
    }
    let root = root.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        for call in &calls {
            super::live::remove(&root, call);
        }
    })
    .await;
}

async fn abandon_prepared_invocation_async(store: &mut AsyncStore, call_id: &str) -> Result<()> {
    retry_invocation_cleanup_async(
        store,
        call_id,
        "abandoned_preparation",
        "UPDATE invocations SET state='abandoned_preparation', updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
    )
    .await
}

async fn interrupt_dispatched_invocation_async(
    store: &mut AsyncStore,
    call_id: &str,
) -> Result<()> {
    retry_invocation_cleanup_async(
        store,
        call_id,
        "interrupted",
        "UPDATE invocations SET state='interrupted', updated=?2 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
    )
    .await
}

const STOPPED_INVOCATION_CLEANUP_SQL: &str = "UPDATE invocations
         SET state = CASE state
             WHEN 'prepared' THEN 'abandoned_preparation'
             WHEN 'probe_prepared' THEN 'abandoned_preparation'
             WHEN 'responded' THEN 'canceled_response'
             WHEN 'dispatched' THEN 'interrupted'
             WHEN 'probe_dispatched' THEN 'interrupted'
             ELSE state
         END,
         updated = ?2
         WHERE id = ?1
           AND state IN ('prepared','probe_prepared','dispatched','probe_dispatched','responded')";

async fn cleanup_stopped_invocation_async(
    store: &mut AsyncStore,
    root: &Path,
    call_id: &str,
) -> Result<()> {
    let res = retry_invocation_cleanup_async(
        store,
        call_id,
        "stopped_cleanup",
        STOPPED_INVOCATION_CLEANUP_SQL,
    )
    .await;
    remove_live_progress_async(root, call_id).await;
    res
}

fn cancel_responded_invocation(store: &mut Store, call_id: &str) -> Result<()> {
    retry_invocation_cleanup(
        store,
        call_id,
        "canceled_response",
        "UPDATE invocations SET state='canceled_response', updated=?2 WHERE id=?1 AND state='responded'",
    )
}

async fn cancel_responded_invocation_async(store: &mut AsyncStore, call_id: &str) -> Result<()> {
    retry_invocation_cleanup_async(
        store,
        call_id,
        "canceled_response",
        "UPDATE invocations SET state='canceled_response', updated=?2 WHERE id=?1 AND state='responded'",
    )
    .await
}

fn cleanup_worker_invocations_tx(
    db: &rusqlite::Transaction<'_>,
    work: &str,
    actor: &str,
    pause_on_uncertain: bool,
) -> Result<Vec<String>> {
    // Exclude 'responded' invocations: a completed provider response is never
    // downgraded to 'interrupted' or erased; it remains intact for adoption or
    // explicit cancellation/rejection against its exact authority.
    let mut stmt = db.prepare(
        "SELECT id, state FROM invocations
         WHERE actor=?1 AND work=?2
           AND state IN ('prepared','dispatched','probe_prepared','probe_dispatched')",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![actor, work], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    let mut calls = Vec::with_capacity(rows.len());
    let ts = now();
    for (call, state) in rows {
        let uncertain = state.ends_with("dispatched");
        let next_state = if uncertain {
            "uncertain"
        } else {
            "abandoned_preparation"
        };
        let changed = db.execute(
            "UPDATE invocations SET state=?2, updated=?3 WHERE id=?1 AND state=?4",
            params![call, next_state, ts, state],
        )?;
        if changed == 1 {
            store::event(
                db,
                work,
                "runtime",
                actor,
                "recovered_invocation",
                &json!({
                    "invocation": call,
                    "prior_state": state,
                    "remote_result_unknown": uncertain,
                    "automatic_retry": false,
                }),
                Some(&call),
            )?;
            if uncertain && pause_on_uncertain {
                pause(
                    db,
                    actor,
                    "Interrupted provider dispatch requires explicit review/resume; remote effects or charges may remain",
                    Some(&call),
                )?;
            }
            calls.push(call);
        }
    }
    Ok(calls)
}

fn cleanup_worker_leftovers_tx(
    db: &rusqlite::Transaction<'_>,
    work: &str,
    actor: &str,
    pause_on_uncertain: bool,
) -> Result<Vec<String>> {
    let calls = cleanup_worker_invocations_tx(db, work, actor, pause_on_uncertain)?;
    reconcile_dispatched_outbox(db, Some(work), Some(actor), pause_on_uncertain)?;
    Ok(calls)
}

fn has_worker_leftovers(store: &Store, work: &str, actor: &str) -> Result<bool> {
    Ok(store.db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM invocations
            WHERE actor=?1 AND work=?2
              AND state IN ('prepared','dispatched','probe_prepared','probe_dispatched')
         ) OR EXISTS(
            SELECT 1 FROM outbox
            WHERE actor=?1 AND work=?2 AND state='dispatched'
         )",
        params![actor, work],
        |r| r.get(0),
    )?)
}

async fn cleanup_worker_leftovers_async(
    store: &mut AsyncStore,
    root: &Path,
    work: &str,
    actor: &str,
    pause_on_uncertain: bool,
) -> Result<Vec<String>> {
    let has_leftovers = {
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        store
            .retry_busy(move |s| has_worker_leftovers(s, &work_owned, &actor_owned))
            .await?
    };
    if !has_leftovers {
        return Ok(Vec::new());
    }
    let work_owned = work.to_owned();
    let actor_owned = actor.to_owned();
    let cleaned_calls = store
        .retry_busy_tx(move |db| {
            cleanup_worker_leftovers_tx(db, &work_owned, &actor_owned, pause_on_uncertain)
        })
        .await?;
    remove_live_progress_batch_async(root, cleaned_calls.clone()).await;
    Ok(cleaned_calls)
}

const PROVIDER_OUTPUT_ZSTD_MAGIC: &[u8; 8] = b"\0AIPZST1";

struct PreparedAttemptEvidence {
    public_bytes: Vec<u8>,
    public_digest: String,
    provider_output: Option<(String, Vec<u8>)>,
}

/// Pre-serialize, hash, and zstd-compress provider output items outside SQLite's
/// `BEGIN IMMEDIATE` write lock so concurrent personas never stall behind compression.
fn prepare_attempt_evidence(attempt: &provider::AttemptReceipt) -> Result<PreparedAttemptEvidence> {
    if attempt.private_output_items.is_none() {
        let public_bytes = serde_json::to_vec(attempt)?;
        let public_digest = crate::store::sha256_bytes(&public_bytes);
        return Ok(PreparedAttemptEvidence {
            public_bytes,
            public_digest,
            provider_output: None,
        });
    }
    let mut public = serde_json::to_value(attempt)?;
    let items = public
        .as_object_mut()
        .and_then(|r| r.remove("private_output_items"))
        .filter(|v| !v.is_null())
        .ok_or_else(|| failure("Missing returned provider items"))?;
    let summary = provider::retained_output_metadata(&items)
        .ok_or_else(|| failure("Invalid retained provider output metadata"))?;
    let raw_bytes = serde_json::to_vec(&items)?;
    let items_digest = crate::store::sha256_bytes(&raw_bytes);
    public["output_items"] = summary;
    public["output_items_sha256"] = json!(items_digest);
    let public_bytes = serde_json::to_vec(&public)?;
    let public_digest = crate::store::sha256_bytes(&public_bytes);
    let stored_bytes = if raw_bytes.len() >= 128 {
        if let Ok(comp) = zstd::bulk::compress(&raw_bytes, 3) {
            if comp.len() + 16 < raw_bytes.len() {
                let mut framed = Vec::with_capacity(16 + comp.len());
                framed.extend_from_slice(PROVIDER_OUTPUT_ZSTD_MAGIC);
                framed.extend_from_slice(&(raw_bytes.len() as u64).to_le_bytes());
                framed.extend_from_slice(&comp);
                framed
            } else {
                raw_bytes
            }
        } else {
            raw_bytes
        }
    } else {
        raw_bytes
    };
    Ok(PreparedAttemptEvidence {
        public_bytes,
        public_digest,
        provider_output: Some((items_digest, stored_bytes)),
    })
}

fn store_prepared_attempt_evidence(
    db: &rusqlite::Connection,
    attempt: &provider::AttemptReceipt,
    prepared: &PreparedAttemptEvidence,
) -> Result<String> {
    store::put_prehashed_bytes(
        db,
        &prepared.public_digest,
        "application/json",
        &prepared.public_bytes,
    )?;
    if let Some((items_digest, stored_bytes)) = &prepared.provider_output {
        match db.execute(
            "INSERT OR IGNORE INTO provider_outputs(receipt,digest,bytes) VALUES(?1,?2,?3)",
            params![&prepared.public_digest, items_digest, stored_bytes.as_slice()],
        ) {
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
                if msg.contains("no such table") =>
            {
                return super::provider_evidence::save(db, attempt);
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(prepared.public_digest.clone())
}

enum MeasuredSpeedSample {
    LocalLlm {
        model_id: String,
        tok_s: f64,
    },
    ColabCli {
        model_id: String,
        endpoint_hint: Option<String>,
        tok_s: f64,
    },
}

fn record_measured_speed_fire_and_forget(sample: MeasuredSpeedSample) {
    drop(tokio::task::spawn_blocking(move || match sample {
        MeasuredSpeedSample::LocalLlm { model_id, tok_s } => {
            crate::local_llm::catalog::BenchmarkStore::record_measured_speed(&model_id, tok_s);
        }
        MeasuredSpeedSample::ColabCli {
            model_id,
            endpoint_hint,
            tok_s,
        } => {
            if let Some(state) = crate::colab_cli::runtime::load_live_colab_state() {
                let raw_endpoint = endpoint_hint.unwrap_or_else(|| {
                    crate::colab_cli::runtime::default_endpoint_base(
                        crate::colab_cli::DEFAULT_COLAB_CLI_PORT,
                    )
                });
                let matches = crate::colab_cli::normalize_colab_endpoint_base(&raw_endpoint)
                    .ok()
                    .is_some_and(|base| {
                        crate::colab_cli::runtime::endpoint_matches_managed(&state, &base)
                    });
                if matches {
                    crate::colab_cli::runtime::ColabBenchmarkStore::record_measured_speed(
                        state.accelerator,
                        state.engine,
                        &model_id,
                        tok_s,
                    );
                }
            }
        }
    }));
}

fn is_output_recovery_cause(cause: Option<&str>) -> bool {
    matches!(
        cause,
        Some("max_output_tokens" | "local_output_limit" | "runaway_repetition")
    )
}

#[derive(Debug)]
struct InvocationCanceled(String);

impl std::fmt::Display for InvocationCanceled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvocationCanceled {}

fn provider_error_is_cancelled(error: &provider::ProviderError) -> bool {
    matches!(
        error,
        provider::ProviderError::Attempt {
            failure: provider::Failure::Cancelled,
            ..
        } | provider::ProviderError::Rejected(provider::Failure::Cancelled)
    )
}

fn boxed_error_is_provider_cancelled(error: &super::Error) -> bool {
    error
        .downcast_ref::<provider::ProviderError>()
        .is_some_and(provider_error_is_cancelled)
}

#[derive(Clone, Copy)]
struct ExpectedControlRevs {
    global: i64,
    work: i64,
    persona: i64,
}

#[derive(Clone)]
struct DecisionFreshnessAnchor {
    work_revision: Option<i64>,
    work_reference: Option<String>,
    persona_revision: i64,
    participation_revision: i64,
    control_versions: Value,
    expected_control_revs: Option<ExpectedControlRevs>,
}

impl DecisionFreshnessAnchor {
    fn from_snapshot(snapshot: &Snapshot) -> Self {
        let work_reference = snapshot_work_reference(&snapshot.data).map(str::to_owned);
        let work_revision = work_reference
            .as_deref()
            .and_then(|r| r.strip_prefix("work:"))
            .and_then(|rest| rest.strip_prefix(&snapshot.work))
            .and_then(|rest| rest.strip_prefix('@'))
            .and_then(|rev| rev.parse::<i64>().ok())
            .filter(|rev| {
                Some(format!("work:{}@{rev}", snapshot.work).as_str()) == work_reference.as_deref()
            });
        let control_versions = snapshot.data["control_versions"].clone();
        let expected_control_revs = control_versions.as_object().and_then(|obj| {
            if obj.len() != 3 {
                return None;
            }
            let global = obj.get("global").and_then(Value::as_i64)?;
            let work = obj
                .get(&format!("work:{}", snapshot.work))
                .and_then(Value::as_i64)?;
            let persona = obj
                .get(&format!("persona:{}", snapshot.actor))
                .and_then(Value::as_i64)?;
            Some(ExpectedControlRevs {
                global,
                work,
                persona,
            })
        });
        Self {
            work_revision,
            work_reference,
            persona_revision: snapshot.persona_revision,
            participation_revision: snapshot.participation_revision,
            control_versions,
            expected_control_revs,
        }
    }
}

fn check_decision_heads_stale(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    anchor: &DecisionFreshnessAnchor,
) -> Result<bool> {
    let part_id = format!("{work}/{actor}");
    let mut stmt = db.prepare_cached(
        "SELECT
            (SELECT revision FROM heads WHERE kind='work' AND id=?1),
            (SELECT revision FROM heads WHERE kind='persona' AND id=?2),
            (SELECT revision FROM heads WHERE kind='participation' AND id=?3)",
    )?;
    let (cur_work_rev, cur_persona_rev, cur_part_rev): (Option<i64>, Option<i64>, Option<i64>) =
        stmt.query_row(params![work, actor, &part_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    if let Some(expected_work_rev) = anchor.work_revision {
        if cur_work_rev != Some(expected_work_rev) {
            return Ok(true);
        }
    } else if let Some(expected_work_ref) = anchor.work_reference.as_deref() {
        let Some(rev) = cur_work_rev else {
            return Ok(true);
        };
        if format!("work:{work}@{rev}") != expected_work_ref {
            return Ok(true);
        }
    }
    if cur_persona_rev != Some(anchor.persona_revision)
        || cur_part_rev != Some(anchor.participation_revision)
    {
        return Ok(true);
    }
    Ok(false)
}

fn check_decision_anchor_stale(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    anchor: &DecisionFreshnessAnchor,
) -> Result<bool> {
    if check_decision_heads_stale(db, work, actor, anchor)? {
        return Ok(true);
    }
    if anchor.control_versions.is_object()
        && store::control_versions(db, work, actor)? != anchor.control_versions
    {
        return Ok(true);
    }
    Ok(false)
}

fn snapshot_is_stale(db: &rusqlite::Connection, snapshot: &Snapshot) -> Result<bool> {
    let anchor = DecisionFreshnessAnchor::from_snapshot(snapshot);
    check_decision_anchor_stale(db, &snapshot.work, &snapshot.actor, &anchor)
}

enum StreamPollOutcome {
    Running { data_version: Option<i64> },
    Stopped,
    Stale,
    Busy,
}

fn poll_stream_heads_blocking(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    anchor: &DecisionFreshnessAnchor,
    last_dv: Option<i64>,
) -> StreamPollOutcome {
    let cur_dv: Option<i64> = db.query_row("PRAGMA data_version", [], |r| r.get(0)).ok();
    if cur_dv.is_some() && cur_dv == last_dv {
        return StreamPollOutcome::Running {
            data_version: cur_dv,
        };
    }
    match check_decision_heads_stale(db, work, actor, anchor) {
        Ok(true) => StreamPollOutcome::Stale,
        Ok(false) => StreamPollOutcome::Running {
            data_version: cur_dv,
        },
        Err(ref err) if is_transient_sqlite_busy(err) => StreamPollOutcome::Busy,
        Err(_) => StreamPollOutcome::Running {
            data_version: last_dv,
        },
    }
}

async fn handle_colab_setup_failure_for_invocation(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    call_id: &str,
    setup_err: ColabSetupFailure,
    probe: bool,
) -> Result<super::Error> {
    let (clean_error, db_stopped) = {
        let raw = setup_err.raw_error.clone();
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        store
            .run(move |s| -> Result<_> {
                let clean = sanitize_user_facing_error_for_db(&s.db, &raw);
                let stopped = store::stopped(&s.db, &work_owned, &actor_owned)?.is_some();
                Ok((clean, stopped))
            })
            .await?
    };
    if crate::process_control::signal().is_some()
        || db_stopped
        || is_colab_setup_cancelled(&setup_err.raw_error)
    {
        abandon_prepared_invocation_async(store, call_id).await?;
        return Ok(Box::new(InvocationCanceled(clean_error)));
    }
    let (outcome, clean_error) = schedule_colab_pre_dispatch_recovery_async(
        store,
        work,
        actor,
        Some(call_id),
        &setup_err.raw_error,
        setup_err.cooldown_remaining,
        probe,
    )
    .await?;
    match outcome {
        ColabRecoveryOutcome::Scheduled => Ok(failure(clean_error)),
        ColabRecoveryOutcome::Exhausted => {
            let _ = abandon_prepared_invocation_async(store, call_id).await;
            Ok(failure(format!(
                "Google Colab bridge setup failed after {MAX_COLAB_PRE_DISPATCH_RETRIES} automatic recovery attempts: {clean_error}"
            )))
        }
        ColabRecoveryOutcome::NotEligible => {
            let _ = abandon_prepared_invocation_async(store, call_id).await;
            Ok(failure(clean_error))
        }
    }
}

struct DecisionInvokeMeta {
    anchor: DecisionFreshnessAnchor,
    ordinary: bool,
}

pub async fn invoke(
    root: &Path,
    work: &str,
    actor: &str,
    settings: provider::DirectSettings,
    request: provider::ProviderRequest,
    probe: bool,
) -> Result<provider::ProviderOutput> {
    let mut store = AsyncStore::open(root).await?;
    let cfg = store.retry_busy(|s| config(s)).await?;
    let urgency_tier = if probe {
        DISPATCH_TIER_BACKGROUND
    } else {
        DISPATCH_TIER_READY
    };
    let (output, _) = invoke_inner(
        &mut store,
        work,
        actor,
        cfg,
        settings,
        request,
        probe,
        false,
        urgency_tier,
        PreDispatchGuard::None,
        None,
    )
    .await?;
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
async fn invoke_inner(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    cfg: Config,
    settings: provider::DirectSettings,
    request: provider::ProviderRequest,
    probe: bool,
    defer_benchmark: bool,
    urgency_tier: u8,
    pre_guard: PreDispatchGuard,
    decision_meta: Option<DecisionInvokeMeta>,
) -> Result<(provider::ProviderOutput, Option<MeasuredSpeedSample>)> {
    let root = store.root.clone();
    let call_id = request.invocation_id.clone();
    let is_local_llm = settings.mode == provider::AccessMode::LocalLlm;
    let is_colab_cli = settings.mode == provider::AccessMode::ColabCli;
    let local_model_id = is_local_llm.then(|| settings.model.clone());
    let colab_model_id = is_colab_cli.then(|| settings.model.clone());
    let endpoint_probe_cache_key: Option<String> = if is_local_llm {
        cfg.local_llm.as_ref().and_then(|local| {
            let mut norm = local.clone();
            norm.normalize();
            let base =
                crate::local_llm::normalize_loopback_endpoint_base(&norm.endpoint_base).ok()?;
            Some(format!("local:{base}:{}", settings.model))
        })
    } else if is_colab_cli {
        resolve_colab_target(&cfg, &settings)
            .ok()
            .flatten()
            .map(|(base, req)| format!("colab:{base}:{}", req.model_id))
    } else {
        None
    };
    let colab_endpoint_base = is_colab_cli
        .then(|| {
            settings
                .endpoint_url
                .clone()
                .or_else(|| cfg.colab_cli.as_ref().map(|c| c.endpoint_base.clone()))
        })
        .flatten();
    let prompt_bytes = request.prompt.len();
    let dispatch_tier = if probe {
        DISPATCH_TIER_BACKGROUND
    } else {
        urgency_tier
    };
    // Reuse a matching pre-acquired dispatch slot (from `decision()`), or acquire
    // the base semaphore/lifecycle guard now (`semaphore -> startup -> lifecycle`).
    let (mut local_llm_guard, mut colab_guard) = match pre_guard {
        PreDispatchGuard::LocalLlm(g) if is_local_llm => (Some(g), None),
        PreDispatchGuard::ColabCli(g) if is_colab_cli => (None, Some(g)),
        other => {
            drop(other);
            let local_g = if is_local_llm {
                match acquire_local_llm_guard_base(
                    &root,
                    work,
                    actor,
                    Some(&call_id),
                    &cfg,
                    &settings,
                    dispatch_tier,
                    DispatchWaitCancel::StoppedOnly,
                    None,
                )
                .await
                {
                    Ok(guard) => Some(guard),
                    Err(err) => {
                        if let Err(cleanup_err) =
                            abandon_prepared_invocation_async(store, &call_id).await
                        {
                            if err.downcast_ref::<InvocationCanceled>().is_some() {
                                return Err(cleanup_err);
                            }
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };
            let colab_g = if is_colab_cli {
                match acquire_colab_cli_guard_base(
                    &root,
                    work,
                    actor,
                    Some(&call_id),
                    &cfg,
                    &settings,
                    dispatch_tier,
                    DispatchWaitCancel::StoppedOnly,
                    None,
                )
                .await
                {
                    Ok(guard) => Some(guard),
                    Err(setup_err) => {
                        let err = handle_colab_setup_failure_for_invocation(
                            store, work, actor, &call_id, setup_err, probe,
                        )
                        .await?;
                        return Err(err);
                    }
                }
            } else {
                None
            };
            (local_g, colab_g)
        }
    };
    // Now `prompt_bytes` is known: attach prefill-only `heavy_dispatch` lock if constrained GPU.
    if let Some(g) = local_llm_guard.as_mut() {
        if let Err(err) =
            attach_local_llm_heavy_guard(g, &root, work, actor, &cfg, &settings, prompt_bytes).await
        {
            if let Err(cleanup_err) = abandon_prepared_invocation_async(store, &call_id).await {
                if err.downcast_ref::<InvocationCanceled>().is_some() {
                    return Err(cleanup_err);
                }
            }
            return Err(err);
        }
    }
    if let Some(g) = colab_guard.as_mut() {
        if let Err(setup_err) = attach_colab_cli_heavy_guard(
            g,
            &root,
            work,
            actor,
            Some(&call_id),
            &cfg,
            &settings,
            prompt_bytes,
        )
        .await
        {
            let err = handle_colab_setup_failure_for_invocation(
                store, work, actor, &call_id, setup_err, probe,
            )
            .await?;
            return Err(err);
        }
    }
    let (prepared, intent) = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::task::spawn_blocking(move || -> Result<_> {
            let provider = connect(settings, &cfg)?;
            let intent = provider.intent();
            Ok((provider.prepare(request)?, intent))
        }),
    )
    .await
    {
        Ok(Ok(Ok(pair))) => pair,
        Ok(Ok(Err(err))) => {
            let _ = abandon_prepared_invocation_async(store, &call_id).await;
            return Err(err);
        }
        Ok(Err(err)) => {
            let _ = abandon_prepared_invocation_async(store, &call_id).await;
            return Err(err.into());
        }
        Err(_) => {
            let _ = abandon_prepared_invocation_async(store, &call_id).await;
            return Err(failure("provider credential/request preparation timed out"));
        }
    };
    let audit = prepared.audit().clone();
    let audit_prepared = match store::prepare_put(&audit) {
        Ok(prepared_put) => prepared_put,
        Err(err) => {
            let _ = abandon_prepared_invocation_async(store, &call_id).await;
            return Err(err);
        }
    };
    // Pre-load authority metadata OUTSIDE `BEGIN IMMEDIATE` when not passed by `decision()`
    // so SQLite's write lock never stalls rehydrating a 500 KB `Snapshot`.
    let probe_authority = if probe {
        let call_owned = call_id.clone();
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        match store
            .retry_busy(move |s| -> Result<Option<(String, String, i64, Option<String>)>> {
                if store::stopped(&s.db, &work_owned, &actor_owned)?.is_some()
                    || crate::process_control::signal().is_some()
                {
                    return Ok(None);
                }
                let object: String = s.db.query_row(
                    "SELECT snapshot FROM invocations WHERE id=?1",
                    [&call_owned],
                    |r| r.get(0),
                )?;
                let prepared_val: Value = store::object(&s.db, &object)?;
                let original = prepared_val["source_invocation"]
                    .as_str()
                    .ok_or_else(|| failure("Comparison lacks its authorizing decision"))?;
                let src = source_snapshot(&s.db, original)?;
                Ok(Some((
                    src.actor,
                    src.work,
                    src.persona_revision,
                    snapshot_work_reference(&src.data).map(str::to_owned),
                )))
            })
            .await
        {
            Ok(Some(auth)) => Some(auth),
            Ok(None) => {
                abandon_prepared_invocation_async(store, &call_id).await?;
                return Err(Box::new(InvocationCanceled(
                    "control stopped before provider dispatch".into(),
                )));
            }
            Err(err) => {
                let _ = abandon_prepared_invocation_async(store, &call_id).await;
                return Err(err);
            }
        }
    } else {
        None
    };
    let resolved_meta = if probe {
        None
    } else if let Some(meta) = decision_meta {
        Some(meta)
    } else {
        let call_owned = call_id.clone();
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        match store
            .retry_busy(move |s| -> Result<Option<DecisionInvokeMeta>> {
                let Ok(snap) = source_snapshot(&s.db, &call_owned) else {
                    return Ok(None);
                };
                let ordinary = snap.invocation == call_owned
                    && snap.actor == actor_owned
                    && snap.work == work_owned
                    && snap.model.is_some()
                    && !super::tray::has_context_recovery(&snap.data);
                Ok(Some(DecisionInvokeMeta {
                    anchor: DecisionFreshnessAnchor::from_snapshot(&snap),
                    ordinary,
                }))
            })
            .await
        {
            Ok(meta) => meta,
            Err(err) => {
                let _ = abandon_prepared_invocation_async(store, &call_id).await;
                return Err(err);
            }
        }
    };
    let decision_anchor = resolved_meta.as_ref().map(|m| m.anchor.clone());
    // Only ordinary active-character decisions can have a public draft. A
    // missing or unreadable observation must not prevent provider dispatch.
    let ordinary = !probe && resolved_meta.as_ref().is_some_and(|m| m.ordinary);
    enum PreDispatchOutcome {
        Dispatched,
        Stopped,
        Stale,
    }
    let pre_dispatch = {
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let call_id_owned = call_id.clone();
        let anchor_for_tx = decision_anchor.clone();
        match store
            .retry_busy_tx(move |db| {
                if store::stopped(db, &work_owned, &actor_owned)?.is_some()
                    || crate::process_control::signal().is_some()
                {
                    db.execute(
                        "UPDATE invocations SET state='abandoned_preparation',updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
                        params![&call_id_owned, now()],
                    )?;
                    return Ok(PreDispatchOutcome::Stopped);
                }
                if probe {
                    let (ref src_actor, ref src_work, src_persona_rev, ref src_work_ref) =
                        probe_authority
                            .as_ref()
                            .ok_or_else(|| failure("Comparison lacks its authorizing decision"))?;
                    check_assessment_authority_fields(
                        db,
                        src_actor,
                        src_work,
                        *src_persona_rev,
                        src_work_ref.as_deref(),
                    )?;
                } else {
                    let current = store::required(db, "work", &work_owned)?;
                    if current.body["last_dissolution"].is_string() {
                        let prior = anchor_for_tx
                            .as_ref()
                            .and_then(|a| a.work_reference.as_deref())
                            .ok_or_else(|| failure("Missing prepared activity revision"))?;
                        if prior != current.reference.handle()
                            && store::exact(db, prior)?.body["last_dissolution"]
                                != current.body["last_dissolution"]
                        {
                            return Err(failure(
                                "The activity ended after this decision was prepared",
                            ));
                        }
                    }
                    if let Some(anchor) = anchor_for_tx.as_ref() {
                        if check_decision_anchor_stale(db, &work_owned, &actor_owned, anchor)? {
                            db.execute(
                                "UPDATE invocations SET state='abandoned_preparation',updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
                                params![&call_id_owned, now()],
                            )?;
                            return Ok(PreDispatchOutcome::Stale);
                        }
                    }
                }
                store::write_prepared_put(db, &audit_prepared)?;
                let changed = db.execute(
                    "UPDATE invocations SET state=?2,receipt=?3,updated=?4 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
                    params![
                        &call_id_owned,
                        if probe { "probe_dispatched" } else { "dispatched" },
                        &audit_prepared.digest,
                        now()
                    ],
                )?;
                if changed != 1 {
                    return Err(failure("provider dispatch no longer owned"));
                }
                Ok(PreDispatchOutcome::Dispatched)
            })
            .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                let _ = abandon_prepared_invocation_async(store, &call_id).await;
                return Err(err);
            }
        }
    };
    match pre_dispatch {
        PreDispatchOutcome::Dispatched => {}
        PreDispatchOutcome::Stopped => {
            return Err(Box::new(InvocationCanceled(
                "control stopped before provider dispatch".into(),
            )));
        }
        PreDispatchOutcome::Stale => {
            return Err(Box::new(InvocationCanceled(
                "decision authority became stale before provider dispatch".into(),
            )));
        }
    }
    let cancellation = if ordinary {
        provider::Cancellation::with_public_reply(&call_id)
    } else {
        provider::Cancellation::default()
    };
    let mut progress = super::live::Publisher::new(&root, &call_id);
    let pending = prepared.dispatch(cancellation.clone());
    let dispatch_event = if probe {
        "assessment_dispatched"
    } else {
        "decision_dispatched"
    };
    emit_runner_jsonl(json!({
        "event": dispatch_event,
        "actor": actor,
        "work": work,
        "invocation": call_id,
        "model": intent.model,
        "effort": intent.effort,
        "prompt_bytes": audit.prompt_bytes,
    }));
    let dispatch_started = std::time::Instant::now();
    let mut last_control_data_version: Option<i64> = None;
    let mut stale_during_stream = false;
    let mut poll_in_flight: Option<
        tokio::task::JoinHandle<(Option<Store>, StreamPollOutcome)>,
    > = None;
    let mut last_db_poll: Option<std::time::Instant> = None;
    tokio::pin!(pending);
    let response = loop {
        tokio::select! {
            value = &mut pending => break value.and_then(|value| value.bound_to(&audit, &intent)),
            joined = async { poll_in_flight.as_mut().expect("guarded").await }, if poll_in_flight.is_some() => {
                poll_in_flight = None;
                match joined {
                    Ok((maybe_store, outcome)) => {
                        if let Some(raw_store) = maybe_store {
                            store.restore_from_blocking(raw_store);
                        } else if decision_anchor.is_some() {
                            let _ = store.ensure_open().await;
                        }
                        match outcome {
                            StreamPollOutcome::Running { data_version } => {
                                last_control_data_version = data_version;
                            }
                            StreamPollOutcome::Stopped => cancellation.cancel(),
                            StreamPollOutcome::Stale => {
                                stale_during_stream = true;
                                cancellation.cancel();
                            }
                            StreamPollOutcome::Busy => {}
                        }
                    }
                    Err(_) => {
                        let _ = store.ensure_open().await;
                    }
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                if crate::process_control::signal().is_some() {
                    cancellation.cancel();
                } else if poll_in_flight.is_none()
                    && last_db_poll.is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(200))
                {
                    last_db_poll = Some(std::time::Instant::now());
                    let raw_store = if decision_anchor.is_some() {
                        if store.inner.is_none() {
                            let _ = store.ensure_open().await;
                        }
                        store.take_for_blocking()
                    } else {
                        None
                    };
                    let poll_root = root.clone();
                    let poll_work = work.to_owned();
                    let poll_actor = actor.to_owned();
                    let poll_anchor = decision_anchor.clone();
                    let prev_dv = last_control_data_version;
                    poll_in_flight = Some(tokio::spawn(async move {
                        if let Some(controls) = cached_workspace_controls(&poll_root).await {
                            if controls.is_stopped(&poll_work, &poll_actor) {
                                return (raw_store, StreamPollOutcome::Stopped);
                            }
                            if poll_anchor.as_ref().is_some_and(|anchor| {
                                controls.control_versions_changed(&poll_work, &poll_actor, anchor)
                            }) {
                                return (raw_store, StreamPollOutcome::Stale);
                            }
                        }
                        let Some(anchor) = poll_anchor else {
                            return (
                                raw_store,
                                StreamPollOutcome::Running {
                                    data_version: prev_dv,
                                },
                            );
                        };
                        let Some(raw_store) = raw_store else {
                            return (None, StreamPollOutcome::Busy);
                        };
                        match tokio::task::spawn_blocking(move || {
                            let outcome = poll_stream_heads_blocking(
                                &raw_store.db,
                                &poll_work,
                                &poll_actor,
                                &anchor,
                                prev_dv,
                            );
                            (raw_store, outcome)
                        })
                        .await
                        {
                            Ok((s, outcome)) => (Some(s), outcome),
                            Err(_) => (None, StreamPollOutcome::Busy),
                        }
                    }));
                }
                progress.observe(&cancellation);
                // Release prefill-only heavy_dispatch lock once streaming progress begins
                // or after the initial 1.5s prefill-stagger window so concurrent personas
                // batch their decode phases simultaneously instead of queueing for 60-150s!
                if (local_llm_guard.as_ref().is_some_and(|g| g.heavy.is_some())
                    || colab_guard.as_ref().is_some_and(|g| g.heavy.is_some()))
                    && (cancellation.stream_bytes() > 0
                        || cancellation.public_reply_since(0).is_some()
                        || dispatch_started.elapsed() >= std::time::Duration::from_millis(1500))
                {
                    if let Some(g) = local_llm_guard.as_mut() {
                        g.release_heavy();
                    }
                    if let Some(g) = colab_guard.as_mut() {
                        g.release_heavy();
                    }
                }
            }
        }
    };
    if let Some(handle) = poll_in_flight.take() {
        match handle.await {
            Ok((maybe_store, outcome)) => {
                if let Some(raw_store) = maybe_store {
                    store.restore_from_blocking(raw_store);
                } else if decision_anchor.is_some() {
                    let _ = store.ensure_open().await;
                }
                if matches!(outcome, StreamPollOutcome::Stale) {
                    stale_during_stream = true;
                }
            }
            Err(_) => {
                let _ = store.ensure_open().await;
            }
        }
    }
    match &response {
        Ok(_) => {
            if let Some(key) = endpoint_probe_cache_key {
                mark_endpoint_probed_healthy(key);
            }
        }
        Err(_) => {
            if is_colab_cli {
                invalidate_endpoint_probed_healthy("colab:");
            } else if is_local_llm {
                invalidate_endpoint_probed_healthy("local:");
            }
        }
    }
    progress.finish().await;
    drop(local_llm_guard);
    drop(colab_guard);
    match response {
        Ok(mut output) => {
            output.attempt.reported_model.clone_from(&output.reported_model);
            let response_digest = crate::store::sha256_bytes(output.response.as_bytes());
            let prepared_evidence = if output.attempt.private_output_items.is_some() {
                let attempt = output.attempt;
                match tokio::task::spawn_blocking(move || -> Result<_> {
                    let prepared = prepare_attempt_evidence(&attempt)?;
                    Ok((attempt, prepared))
                })
                .await
                {
                    Ok(Ok((attempt, prepared))) => {
                        output.attempt = attempt;
                        prepared
                    }
                    Ok(Err(prep_err)) => {
                        let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                        return Err(prep_err);
                    }
                    Err(join_err) => {
                        let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                        return Err(failure(format!(
                            "provider evidence preparation failed: {join_err}"
                        )));
                    }
                }
            } else {
                match prepare_attempt_evidence(&output.attempt) {
                    Ok(prepared) => prepared,
                    Err(prep_err) => {
                        let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                        return Err(prep_err);
                    }
                }
            };
            let work_owned = work.to_owned();
            let actor_owned = actor.to_owned();
            let call_id_owned = call_id.clone();
            let anchor_for_tx = decision_anchor.clone();
            let (output, terminal) = match store
                .retry_busy_tx_with(output, move |db, output| {
                    store::put_prehashed_bytes(
                        db,
                        &response_digest,
                        "application/json",
                        output.response.as_bytes(),
                    )?;
                    let response = &response_digest;
                    let receipt =
                        store_prepared_attempt_evidence(db, &output.attempt, &prepared_evidence)?;
                    let stale = !probe
                        && (stale_during_stream
                            || anchor_for_tx
                                .as_ref()
                                .map(|anchor| {
                                    check_decision_anchor_stale(db, &work_owned, &actor_owned, anchor)
                                })
                                .transpose()?
                                .unwrap_or(false));
                    let stopped = output.disposition != provider::CompletionDisposition::Ready
                        || stale
                        || store::stopped(db, &work_owned, &actor_owned)?.is_some()
                        || crate::process_control::signal().is_some();
                    let mut state = match (probe, stopped) {
                        (true, false) => "probe_complete",
                        (true, true) => "probe_canceled",
                        (false, true) => "canceled_response",
                        (false, false) => "responded",
                    };
                    if !probe {
                        match super::character::verified_supply(db, &call_id_owned, &receipt, response) {
                            Ok(Some(body)) => {
                                store::write(
                                    db,
                                    "character_use",
                                    &call_id_owned,
                                    0,
                                    &body,
                                    Some(&call_id_owned),
                                )?;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                state = "unverified_response";
                                store::event(
                                    db,
                                    &work_owned,
                                    "runtime",
                                    &actor_owned,
                                    "character_input_unverified",
                                    &json!({
                                        "invocation": call_id_owned,
                                        "receipt": format!("object:{receipt}"),
                                        "response": format!("object:{response}"),
                                        "reason": sanitize_user_facing_error_for_db(db, &error.to_string()),
                                    }),
                                    Some(&call_id_owned),
                                )?;
                            }
                        }
                    }
                    let snapshot: String = db.query_row(
                        "SELECT snapshot FROM invocations WHERE id=?1",
                        [&call_id_owned],
                        |r| r.get(0),
                    )?;
                    store::write(
                        db,
                        "provider_completion",
                        &call_id_owned,
                        0,
                        &json!({
                            "invocation": call_id_owned,
                            "work": work_owned,
                            "actor": actor_owned,
                            "snapshot": format!("object:{snapshot}"),
                            "response": format!("object:{response}"),
                            "receipt": format!("object:{receipt}"),
                            "disposition": state,
                            "model": output.reported_model,
                            "prompt_sha256": output.attempt.audit.prompt_sha256,
                            "wire_sha256": output.attempt.audit.request_sha256,
                        }),
                        Some(&call_id_owned),
                    )?;
                    let changed = db.execute(
                        "UPDATE invocations SET state=?2,response=?3,receipt=?4,updated=?5 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                        params![&call_id_owned, state, response, receipt, now()],
                    )?;
                    if changed != 1 {
                        return Err(failure("provider completion no longer owned"));
                    }
                    Ok(state)
                })
                .await
            {
                Ok(pair) => pair,
                Err(db_err) => {
                    let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                    return Err(db_err);
                }
            };
            if !matches!(terminal, "responded" | "probe_complete") {
                let msg = format!("Completed provider response retained with disposition {terminal}");
                if terminal == "canceled_response" {
                    return Err(Box::new(InvocationCanceled(msg)));
                }
                return Err(failure(msg));
            }
            let measured_tok_s = output
                .attempt
                .stream_progress
                .as_ref()
                .and_then(|p| p.get("measured_decode_tok_s"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0);
            let speed_sample = measured_tok_s.and_then(|tok_s| {
                if let Some(model_id) = local_model_id {
                    Some(MeasuredSpeedSample::LocalLlm { model_id, tok_s })
                } else {
                    colab_model_id.map(|model_id| MeasuredSpeedSample::ColabCli {
                        model_id,
                        endpoint_hint: colab_endpoint_base,
                        tok_s,
                    })
                }
            });
            if !defer_benchmark {
                if let Some(sample) = speed_sample {
                    record_measured_speed_fire_and_forget(sample);
                }
                Ok((output, None))
            } else {
                Ok((output, speed_sample))
            }
        }
        Err(error) => {
            let raw_err_str = error.to_string();
            let clean_error = {
                let raw = raw_err_str;
                store
                    .run(move |s| Ok(sanitize_user_facing_error_for_db(&s.db, &raw)))
                    .await?
            };
            let error_is_cancelled = provider_error_is_cancelled(&error);
            let prepared_err_evidence = if error_is_cancelled {
                None
            } else {
                match &error {
                    provider::ProviderError::Attempt { receipt, .. } => {
                        match prepare_attempt_evidence(receipt) {
                            Ok(prepared) => Some(prepared),
                            Err(prep_err) => {
                                let _ =
                                    interrupt_dispatched_invocation_async(store, &call_id)
                                        .await;
                                return Err(prep_err);
                            }
                        }
                    }
                    _ => None,
                }
            };
            let work_owned = work.to_owned();
            let actor_owned = actor.to_owned();
            let call_id_owned = call_id.clone();
            let clean_for_tx = clean_error.clone();
            let anchor_for_tx = decision_anchor.clone();
            let (error, (was_cancelled, recovery_outcome)) = match store
                .retry_busy_tx_with(error, move |db, error| {
                    let stale = !probe
                        && (stale_during_stream
                            || anchor_for_tx
                                .as_ref()
                                .map(|anchor| {
                                    check_decision_anchor_stale(
                                        db,
                                        &work_owned,
                                        &actor_owned,
                                        anchor,
                                    )
                                })
                                .transpose()?
                                .unwrap_or(false));
                    let cancelled = error_is_cancelled
                        || stale
                        || crate::process_control::signal().is_some()
                        || store::stopped(db, &work_owned, &actor_owned)?.is_some();
                    if cancelled {
                        // Keep the original dispatch RequestAudit digest in `receipt` so
                        // accounting and usage verifiers accept `('interrupted', NULL)` cleanly.
                        db.execute(
                            "UPDATE invocations SET state='interrupted',updated=?2 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                            params![&call_id_owned, now()],
                        )?;
                        return Ok((true, recovery::ScheduleOutcome::NotEligible));
                    }
                    let receipt = match (&*error, prepared_err_evidence.as_ref()) {
                        (provider::ProviderError::Attempt { receipt, .. }, Some(prepared)) => {
                            store_prepared_attempt_evidence(db, receipt, prepared)?
                        }
                        _ => store::put(
                            db,
                            &json!({"error":clean_for_tx,"dispatch_observation":"consult prepared receipt; no automatic retry"}),
                        )?,
                    };
                    let changed = db.execute(
                        "UPDATE invocations SET state='provider_failed',receipt=?2,updated=?3 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                        params![&call_id_owned, receipt, now()],
                    )?;
                    if changed != 1 {
                        return Ok((false, recovery::ScheduleOutcome::NotEligible));
                    }
                    let recovery_outcome = recovery::schedule(
                        db,
                        &work_owned,
                        &actor_owned,
                        &call_id_owned,
                        &format!("object:{receipt}"),
                        error,
                        probe,
                    )?;
                    let fresh_inference_scheduled =
                        matches!(recovery_outcome, recovery::ScheduleOutcome::Scheduled);
                    let mut failure_body = json!({
                        "invocation": call_id_owned,
                        "error": clean_for_tx,
                        "receipt": format!("object:{receipt}"),
                        "automatic_retry": fresh_inference_scheduled,
                        "fresh_inference_scheduled": fresh_inference_scheduled,
                    });
                    if let recovery::ScheduleOutcome::Exhausted {
                        consecutive_failures,
                        max_attempts,
                        cause,
                    } = recovery_outcome
                    {
                        failure_body["recovery_exhausted"] = json!(true);
                        failure_body["recovery_cause"] = json!(cause);
                        failure_body["consecutive_failures"] = json!(consecutive_failures);
                        failure_body["max_recovery_attempts"] = json!(max_attempts);
                    }
                    store::event(
                        db,
                        &work_owned,
                        "runtime",
                        &actor_owned,
                        "provider_failure",
                        &failure_body,
                        Some(&call_id_owned),
                    )?;
                    Ok((false, recovery_outcome))
                })
                .await
            {
                Ok(pair) => pair,
                Err(db_err) => {
                    let _ = interrupt_dispatched_invocation_async(store, &call_id).await;
                    return Err(db_err);
                }
            };
            if was_cancelled && !error_is_cancelled {
                return Err(Box::new(InvocationCanceled(clean_error)));
            }
            if !was_cancelled {
                if let recovery::ScheduleOutcome::Exhausted {
                    consecutive_failures,
                    max_attempts,
                    cause,
                } = recovery_outcome
                {
                    return Err(failure(format!(
                        "Provider failed after {max_attempts} automatic recovery attempts ({cause}; {consecutive_failures} consecutive failures): {clean_error}"
                    )));
                }
            }
            Err(error.into())
        }
    }
}

const REJECTION_BACKOFF_SECONDS: &[i64] = &[0, 2, 5, 15, 30];
const MAX_CONSECUTIVE_REJECTIONS: usize = 6;
const MAX_SAME_REASON_REJECTION_STREAK: usize = 4;

struct RejectOutcome {
    safe_error: String,
    consecutive_rejections: usize,
    same_reason_streak: usize,
    delay_seconds: i64,
    auto_paused: bool,
    pause_reason: Option<String>,
    pause_applied: bool,
}

fn emit_rejection_jsonl(work: &str, actor: &str, invocation: &str, outcome: &RejectOutcome) {
    emit_runner_jsonl(json!({
        "event": "decision_rejected",
        "work": work,
        "actor": actor,
        "invocation": invocation,
        "reason": outcome.safe_error,
        "consecutive_rejections": outcome.consecutive_rejections,
        "same_reason_streak": outcome.same_reason_streak,
        "delay_seconds": outcome.delay_seconds,
        "auto_paused": outcome.auto_paused,
    }));
    if outcome.pause_applied {
        if let Some(ref pause_reason) = outcome.pause_reason {
            emit_runner_jsonl(json!({
                "event": "persona_paused",
                "work": work,
                "actor": actor,
                "invocation": invocation,
                "reason": pause_reason,
                "cause": "repeated_decision_rejection",
                "consecutive_rejections": outcome.consecutive_rejections,
                "same_reason_streak": outcome.same_reason_streak,
            }));
        }
    }
}

pub(crate) fn normalize_rejection_reason(reason: &str) -> String {
    let mut collapsed = String::with_capacity(reason.len());
    for word in reason.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(&word.to_ascii_lowercase());
    }
    let bytes = collapsed.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    while i < len {
        let at_boundary =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if at_boundary && bytes[i].is_ascii_lowercase() {
            let mut j = i;
            while j < len
                && (bytes[j].is_ascii_lowercase() || bytes[j].is_ascii_digit() || bytes[j] == b'_')
            {
                j += 1;
            }
            if j > i && j < len && bytes[j] == b':' {
                let kind = &collapsed[i..j];
                let k = j + 1;
                if kind == "object" {
                    let mut m = k;
                    while m < len && bytes[m].is_ascii_hexdigit() {
                        m += 1;
                    }
                    if m - k >= 8 && (m == len || !bytes[m].is_ascii_alphanumeric()) {
                        out.push_str("object:*");
                        i = m;
                        continue;
                    }
                }
                let mut id_end = k;
                while id_end < len
                    && (bytes[id_end].is_ascii_alphanumeric()
                        || matches!(bytes[id_end], b'-' | b'_' | b'/' | b'.'))
                {
                    id_end += 1;
                }
                if id_end > k && id_end < len && bytes[id_end] == b'@' {
                    let rev_start = id_end + 1;
                    let mut rev_end = rev_start;
                    while rev_end < len && bytes[rev_end].is_ascii_digit() {
                        rev_end += 1;
                    }
                    if rev_end > rev_start
                        && (rev_end == len || !bytes[rev_end].is_ascii_alphanumeric())
                    {
                        out.push_str(kind);
                        out.push_str(":*");
                        i = rev_end;
                        continue;
                    }
                }
            }
        }
        if at_boundary && bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if (9..=13).contains(&(j - i))
                && (j == len || !(bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_'))
            {
                out.push_str("<ts>");
                i = j;
                continue;
            }
        }
        let ch = collapsed[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn clip_reason(reason: &str, max_chars: usize) -> String {
    let collapsed = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn reject_tx(
    db: &rusqlite::Transaction<'_>,
    snapshot: &Snapshot,
    error: &str,
) -> Result<Option<RejectOutcome>> {
    let rejected_at = now();
    let response: Option<String> = db.query_row(
        "SELECT response FROM invocations WHERE id=?1",
        [&snapshot.invocation],
        |r| r.get(0),
    )?;
    let changed = db.execute(
        "UPDATE invocations SET state='rejected',updated=?2 WHERE id=?1 AND state='responded'",
        params![snapshot.invocation, rejected_at],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    let latest_accepted: Option<(String, i64)> = db
        .query_row(
            "SELECT id, rowid FROM invocations
             WHERE work=?1 AND actor=?2 AND state='accepted'
               AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
               AND state NOT GLOB 'probe_*'
             ORDER BY rowid DESC LIMIT 1",
            params![snapshot.work, snapshot.actor],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (latest_accepted_rowid, accepted_event_seq) =
        if let Some((acc_id, acc_rowid)) = latest_accepted {
            let event_seq: i64 = db.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE work=?1 AND invocation=?2",
                params![snapshot.work, acc_id],
                |r| r.get(0),
            )?;
            let effects_last_event: i64 = db
                .query_row(
                    "SELECT COALESCE(CAST(json_extract(CAST(o.bytes AS TEXT), '$.last_event') AS INTEGER), 0)
                     FROM heads h JOIN objects o ON o.digest = h.digest
                     WHERE h.kind = 'decision_effects' AND h.id = ?1
                       AND json_valid(CAST(o.bytes AS TEXT))",
                    [&acc_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            (Some(acc_rowid), event_seq.max(effects_last_event))
        } else {
            (None, 0)
        };
    let operator_seq = recovery::operator_reset_seq(db, &snapshot.work, &snapshot.actor)?;
    let last_reset_seq = accepted_event_seq.max(operator_seq);
    let mut stmt = db.prepare(
        "SELECT json_extract(CAST(o.bytes AS TEXT), '$.reason')
         FROM events e
         JOIN objects o ON o.digest = e.digest
         LEFT JOIN invocations inv ON inv.id = e.invocation
         WHERE e.work = ?1
           AND e.actor = 'runtime'
           AND e.target = ?2
           AND e.kind = 'decision_rejected'
           AND e.seq > ?3
           AND (?4 IS NULL OR inv.rowid IS NULL OR inv.rowid > ?4)
         ORDER BY e.seq ASC",
    )?;
    let prior_reasons: Vec<String> = stmt
        .query_map(
            params![
                snapshot.work,
                snapshot.actor,
                last_reset_seq,
                latest_accepted_rowid
            ],
            |r| Ok(r.get::<_, Option<String>>(0)?.unwrap_or_default()),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    let normalized_current = normalize_rejection_reason(error);
    let prior_same_streak = prior_reasons
        .iter()
        .rev()
        .take_while(|prior| normalize_rejection_reason(prior) == normalized_current)
        .count();
    let consecutive_rejections = prior_reasons.len() + 1;
    let same_reason_streak = prior_same_streak + 1;
    let safe_error = sanitize_user_facing_error_for_db(db, error);
    let pause_reason = if same_reason_streak >= MAX_SAME_REASON_REJECTION_STREAK {
        Some(format!(
            "Auto-paused after {same_reason_streak} consecutive identical decision rejections in {} (latest {}): {}",
            snapshot.work,
            snapshot.invocation,
            clip_reason(&safe_error, 200),
        ))
    } else if consecutive_rejections >= MAX_CONSECUTIVE_REJECTIONS {
        Some(format!(
            "Auto-paused after {consecutive_rejections} consecutive decision rejections in {} (latest {}): {}",
            snapshot.work,
            snapshot.invocation,
            clip_reason(&safe_error, 200),
        ))
    } else {
        None
    };
    let auto_paused = pause_reason.is_some();
    // Do NOT schedule not_before_unix when auto-pausing so pending_rejection returns None
    // and never keeps !watch alive or delays an immediate operator resume.
    let delay_seconds = if auto_paused {
        0
    } else {
        REJECTION_BACKOFF_SECONDS
            [(consecutive_rejections - 1).min(REJECTION_BACKOFF_SECONDS.len() - 1)]
    };
    let not_before_unix = (delay_seconds > 0).then(|| rejected_at.saturating_add(delay_seconds));

    let mut event_body = json!({
        "invocation": snapshot.invocation,
        "reason": safe_error,
        "rejected_response": response.map(|r| format!("object:{r}")),
        "effects_adopted": false,
        "consecutive_rejections": consecutive_rejections,
        "same_reason_streak": same_reason_streak,
        "delay_seconds": delay_seconds,
        "not_before_unix": not_before_unix,
        "automatic_retry": !auto_paused,
        "auto_paused": auto_paused,
        "max_consecutive_rejections": MAX_CONSECUTIVE_REJECTIONS,
        "max_same_reason_streak": MAX_SAME_REASON_REJECTION_STREAK,
    });
    if let Some(ref reason) = pause_reason {
        event_body["pause_reason"] = json!(reason);
    }
    store::event(
        db,
        &snapshot.work,
        "runtime",
        &snapshot.actor,
        "decision_rejected",
        &event_body,
        Some(&snapshot.invocation),
    )?;
    let mut pause_applied = false;
    if let Some(ref reason) = pause_reason {
        let scope = format!("persona:{}", snapshot.actor);
        pause_applied = !runtime_pause_blocked_by_existing_control(db, &scope)?;
        if pause_applied {
            // MUST pass `None` as invocation so `Refused::load` / `provider_evidence::unadopted_reply`
            // never sees a `control` version or `control_changed` event tagged with `snapshot.invocation`.
            pause(db, &snapshot.actor, reason, None)?;
        }
    }
    Ok(Some(RejectOutcome {
        safe_error,
        consecutive_rejections,
        same_reason_streak,
        delay_seconds,
        auto_paused,
        pause_reason,
        pause_applied,
    }))
}

fn reject(store: &mut Store, snapshot: &Snapshot, error: &str) -> Result<Option<RejectOutcome>> {
    retry_busy_transaction(store, |db| reject_tx(db, snapshot, error))
}

async fn reject_async(
    store: &mut AsyncStore,
    snapshot: &Snapshot,
    error: &str,
) -> Result<Option<RejectOutcome>> {
    let snap = snapshot.clone();
    let err = error.to_owned();
    store
        .retry_busy_tx(move |db| reject_tx(db, &snap, &err))
        .await
}

fn admission_paused(db: &rusqlite::Connection) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM controls WHERE scope='admission' AND state!='running')",[], |r| r.get(0))?)
}

fn continuation_admissible(db: &rusqlite::Connection, work: &str, actor: &str) -> Result<bool> {
    let Some(record) = store::head(db, "participation", &format!("{work}/{actor}"))? else {
        return Ok(false);
    };
    let part: Participation = serde_json::from_value(record.body)?;
    if part.declined || part.departure.is_some() || part.closed_by_activity.is_some() {
        return Ok(false);
    }
    let Some(persona_record) = store::head(db, "persona", actor)? else {
        return Ok(false);
    };
    if persona_record.body["lifecycle"].as_str() == Some("retired") {
        return Ok(false);
    }
    let has_pending_outbox: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE actor=?1 AND work=?2 AND state='pending')",
        params![actor, work],
        |r| r.get(0),
    )?;
    if has_pending_outbox {
        return Ok(false);
    }
    let has_inflight: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM invocations
            WHERE actor=?1
              AND state IN ('prepared','dispatched','responded','probe_prepared','probe_dispatched')
         ) OR EXISTS(
            SELECT 1 FROM outbox WHERE actor=?1 AND state='dispatched'
         )",
        [actor],
        |r| r.get(0),
    )?;
    if has_inflight {
        return Ok(false);
    }
    let current_unix = now();
    let continuation_ready = part.pending_resume.is_some()
        || match &part.continuation {
            Continuation::Ready { .. } => true,
            Continuation::Stop { .. } => false,
            Continuation::Wait { wake_at_unix, .. } => {
                (*wake_at_unix).is_some_and(|t| t <= current_unix)
                    || store::waiting_arrival(db, &part)?
            }
        };
    if !continuation_ready {
        return Ok(false);
    }
    if let Some(pending_recovery) = recovery::pending_for_work(db, Some(work), actor)? {
        let not_before = pending_recovery["not_before_unix"]
            .as_i64()
            .ok_or_else(|| failure("invalid retained inference recovery time"))?;
        if current_unix < not_before {
            return Ok(false);
        }
    }
    if recovery::pending_rejection(db, work, actor)?.is_some() {
        return Ok(false);
    }
    Ok(true)
}

async fn decision(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    session: Option<&str>,
    shutdown_rx: Option<tokio::sync::watch::Receiver<bool>>,
    urgency_tier: u8,
) -> Result<bool> {
    let root = store.root.clone();

    // Step 1: Lightweight read-only admissibility + provider-mode pre-check (zero write lock).
    let pre_flight = {
        let work_owned = work.to_owned();
        let actor_owned = actor.to_owned();
        let session_owned = session.map(str::to_owned);
        store
            .retry_busy(move |s| -> Result<Option<(Config, provider::DirectSettings)>> {
                let admissible = crate::process_control::signal().is_none()
                    && !admission_paused(&s.db)?
                    && !super::live::finish_requested(&s.db, session_owned.as_deref())?
                    && store::stopped(&s.db, &work_owned, &actor_owned)?.is_none()
                    && continuation_admissible(&s.db, &work_owned, &actor_owned)?;
                if !admissible {
                    return Ok(None);
                }
                let cfg = config(s)?;
                let p = store::required(&s.db, "persona", &actor_owned)?;
                let persona: Persona = serde_json::from_value(p.body)?;
                Ok(Some((cfg, persona.provider)))
            })
            .await?
    };
    let Some((pre_cfg, pre_settings)) = pre_flight else {
        return Ok(false);
    };

    // Step 2: Acquire dispatch slot & ensure Local/Colab backend is ready BEFORE preparing snapshot.
    let cancel_policy = DispatchWaitCancel::PrePrepare { session };
    let pre_guard = match pre_settings.mode {
        provider::AccessMode::LocalLlm => {
            match acquire_local_llm_guard_base(
                &root,
                work,
                actor,
                None,
                &pre_cfg,
                &pre_settings,
                urgency_tier,
                cancel_policy,
                shutdown_rx.clone(),
            )
            .await
            {
                Ok(g) => PreDispatchGuard::LocalLlm(g),
                Err(err) => {
                    if err.downcast_ref::<InvocationCanceled>().is_some()
                        || crate::process_control::signal().is_some()
                        || shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
                        || dispatch_wait_canceled_async(&root, work, actor, cancel_policy).await
                    {
                        return Ok(false);
                    }
                    return Err(err);
                }
            }
        }
        provider::AccessMode::ColabCli => {
            match acquire_colab_cli_guard_base(
                &root,
                work,
                actor,
                None,
                &pre_cfg,
                &pre_settings,
                urgency_tier,
                cancel_policy,
                shutdown_rx.clone(),
            )
            .await
            {
                Ok(g) => PreDispatchGuard::ColabCli(g),
                Err(setup_err) => {
                    if crate::process_control::signal().is_some()
                        || shutdown_rx.as_ref().is_some_and(|rx| *rx.borrow())
                        || is_colab_setup_cancelled(&setup_err.raw_error)
                        || dispatch_wait_canceled_async(&root, work, actor, cancel_policy).await
                    {
                        return Ok(false);
                    }
                    let (outcome, clean_error) = schedule_colab_pre_dispatch_recovery_async(
                        store,
                        work,
                        actor,
                        None,
                        &setup_err.raw_error,
                        setup_err.cooldown_remaining,
                        false,
                    )
                    .await?;
                    match outcome {
                        ColabRecoveryOutcome::Scheduled => return Ok(false),
                        ColabRecoveryOutcome::Exhausted => {
                            return Err(failure(format!(
                                "Google Colab bridge setup failed after {MAX_COLAB_PRE_DISPATCH_RETRIES} automatic recovery attempts: {clean_error}"
                            )));
                        }
                        ColabRecoveryOutcome::NotEligible => return Err(failure(clean_error)),
                    }
                }
            }
        }
        _ => PreDispatchGuard::None,
    };

    // Step 3: With dispatch slot held, prepare the freshest possible snapshot.
    let Some(snapshot) = prepare_decision_snapshot_async(store, work, actor, session).await?
    else {
        drop(pre_guard);
        return Ok(false);
    };

    // Step 4: Decode persona/config and build ProviderRequest on blocking pool.
    let (cfg_now, persona, request) = {
        let snap = snapshot.clone();
        store
            .retry_busy(move |s| -> Result<_> {
                let cfg_now = config(s)?;
                let persona = source_persona(&s.db, &snap)?;
                let request =
                    context::request_for_mode(&s.db, &snap, Some(persona.provider.mode))?;
                Ok((cfg_now, persona, request))
            })
            .await?
    };
    emit_runner_jsonl(json!({
        "event": "decision_prepared",
        "actor": actor,
        "work": work,
        "invocation": snapshot.invocation,
        "model": persona.provider.model,
        "effort": persona.provider.effort,
        "character_model": persona.model,
        "prompt_bytes": request.prompt.len(),
    }));

    // If operator switched persona/workspace provider while waiting for the slot,
    // drop the old guard and let `invoke_inner` acquire the matching one.
    let handoff_guard = if pre_guard.matches(&cfg_now, &persona.provider) {
        pre_guard
    } else {
        drop(pre_guard);
        PreDispatchGuard::None
    };

    let decision_meta = DecisionInvokeMeta {
        anchor: DecisionFreshnessAnchor::from_snapshot(&snapshot),
        ordinary: snapshot.actor == actor
            && snapshot.work == work
            && snapshot.model.is_some()
            && !super::tray::has_context_recovery(&snapshot.data),
    };

    let (output, speed_sample) = match invoke_inner(
        store,
        work,
        actor,
        cfg_now,
        persona.provider,
        request,
        false,
        true,
        urgency_tier,
        handoff_guard,
        Some(decision_meta),
    )
    .await
    {
        Ok(pair) => pair,
        Err(error) => {
            if error.downcast_ref::<InvocationCanceled>().is_some()
                || boxed_error_is_provider_cancelled(&error)
            {
                return Ok(false);
            }
            let (db_stopped, scheduled_rec, pending_ctx_rec) = {
                let work_owned = work.to_owned();
                let actor_owned = actor.to_owned();
                let inv_id = snapshot.invocation.clone();
                store
                    .retry_busy(move |s| -> Result<_> {
                        let stopped = store::stopped(&s.db, &work_owned, &actor_owned)?.is_some();
                        let sched = recovery::scheduled(&s.db, &inv_id)?;
                        let ctx_rec =
                            context::pending_context_recovery(&s.db, &work_owned, &actor_owned)?;
                        Ok((stopped, sched, ctx_rec))
                    })
                    .await?
            };
            if crate::process_control::signal().is_some() || db_stopped {
                cleanup_stopped_invocation_async(store, &root, &snapshot.invocation).await?;
                return Ok(false);
            }
            if let Some(recovery) = scheduled_rec {
                emit_runner_jsonl(json!({"event":"inference_recovery_scheduled","work":work,"actor":actor,"invocation":snapshot.invocation,"recovery":recovery}));
                return Ok(false);
            }
            if let Some(recovery) = pending_ctx_rec {
                if recovery["failed_invocation"] == snapshot.invocation {
                    let event = if is_output_recovery_cause(recovery["cause"].as_str()) {
                        "output_recovery_scheduled"
                    } else {
                        "context_recovery_scheduled"
                    };
                    let work_owned = work.to_owned();
                    let actor_owned = actor.to_owned();
                    let inv_id = snapshot.invocation.clone();
                    let rec_for_tx = recovery.clone();
                    store
                        .retry_busy_tx(move |db| {
                            store::event(
                                db,
                                &work_owned,
                                "runtime",
                                &actor_owned,
                                event,
                                &rec_for_tx,
                                Some(&inv_id),
                            )?;
                            Ok(())
                        })
                        .await?;
                    let mut payload = json!({
                        "event": event,
                        "work": work,
                        "actor": actor,
                        "invocation": snapshot.invocation,
                        "cause": recovery["cause"],
                        "completed_operations_replayed": false,
                    });
                    if !recovery["limit_field"].is_null() {
                        payload["limit_field"] = recovery["limit_field"].clone();
                    }
                    emit_runner_jsonl(payload);
                    return Ok(false);
                }
            }
            return Err(error);
        }
    };

    // Step 5: Adopt response on blocking pool serialized via `WORKSPACE_DB_WRITE_LOCKS`.
    let inv_for_adopt = snapshot.invocation.clone();
    let accepted = store
        .retry_busy_write(move |s| operations::adopt(s, &inv_for_adopt))
        .await;
    if let Some(sample) = speed_sample {
        record_measured_speed_fire_and_forget(sample);
    }
    match accepted {
        Ok(value) => {
            let queued_external = value.operations.iter().any(|o| tools::is_external(&o.tool));
            notify_workspace_wakeup(&root);
            emit_runner_jsonl(json!({
                "event": "decision_accepted",
                "actor": actor,
                "invocation": snapshot.invocation,
                "work_status": value.work.status,
                "continuation": value.continuation,
                "operations": value.operations.iter().map(|o| &o.tool).collect::<Vec<_>>(),
                "usage": output.usage,
            }));
            Ok(queued_external)
        }
        Err(error) if is_transient_sqlite_busy(&error) => Err(error),
        Err(error) => {
            let concurrent_operator_event = error
                .downcast_ref::<super::operations::ConcurrentOperatorEvent>()
                .is_some();
            if concurrent_operator_event {
                cancel_responded_invocation_async(store, &snapshot.invocation).await?;
                notify_workspace_wakeup(&root);
                return Ok(false);
            }
            let err_str = error.to_string();
            let should_cancel = {
                let work_owned = work.to_owned();
                let actor_owned = actor.to_owned();
                let snap = snapshot.clone();
                store
                    .retry_busy(move |s| -> Result<bool> {
                        Ok(crate::process_control::signal().is_some()
                            || store::stopped(&s.db, &work_owned, &actor_owned)?.is_some()
                            || snapshot_is_stale(&s.db, &snap)?)
                    })
                    .await?
            };
            if should_cancel {
                cancel_responded_invocation_async(store, &snapshot.invocation).await?;
                return Ok(false);
            }
            if let Some(outcome) = reject_async(store, &snapshot, &err_str).await? {
                if outcome.pause_applied {
                    invalidate_workspace_control_cache(&root);
                }
                emit_rejection_jsonl(work, actor, &snapshot.invocation, &outcome);
            }
            Ok(false)
        }
    }
}

async fn adopt_orphaned_responded(
    store: &mut AsyncStore,
    work: &str,
    actor: &str,
    call_id: &str,
    snapshot_digest: &str,
) -> Result<bool> {
    let root = store.root.clone();
    remove_live_progress_async(&root, call_id).await;
    let call_for_adopt = call_id.to_owned();
    let accepted = store
        .retry_busy_write(move |s| operations::adopt(s, &call_for_adopt))
        .await;
    match accepted {
        Ok(value) => {
            let queued_external = value.operations.iter().any(|o| tools::is_external(&o.tool));
            notify_workspace_wakeup(&root);
            emit_runner_jsonl(json!({
                "event": "decision_accepted",
                "actor": actor,
                "invocation": call_id,
                "work_status": value.work.status,
                "continuation": value.continuation,
                "operations": value.operations.iter().map(|o| &o.tool).collect::<Vec<_>>(),
                "recovered_orphan_responded": true,
            }));
            Ok(queued_external)
        }
        Err(error) if is_transient_sqlite_busy(&error) => Err(error),
        Err(error) => {
            let concurrent_operator_event = error
                .downcast_ref::<super::operations::ConcurrentOperatorEvent>()
                .is_some();
            if concurrent_operator_event {
                cancel_responded_invocation_async(store, call_id).await?;
                notify_workspace_wakeup(&root);
                return Ok(false);
            }
            let err_str = error.to_string();
            let (snapshot, should_cancel) = {
                let digest_owned = snapshot_digest.to_owned();
                let work_owned = work.to_owned();
                let actor_owned = actor.to_owned();
                store
                    .retry_busy(move |s| -> Result<_> {
                        let snapshot: Snapshot = store::object(&s.db, &digest_owned)?;
                        let cancel = crate::process_control::signal().is_some()
                            || store::stopped(&s.db, &work_owned, &actor_owned)?.is_some()
                            || snapshot_is_stale(&s.db, &snapshot)?;
                        Ok((snapshot, cancel))
                    })
                    .await?
            };
            if should_cancel {
                cancel_responded_invocation_async(store, call_id).await?;
                return Ok(false);
            }
            if let Some(outcome) = reject_async(store, &snapshot, &err_str).await? {
                if outcome.pause_applied {
                    invalidate_workspace_control_cache(&root);
                }
                emit_rejection_jsonl(work, actor, call_id, &outcome);
            }
            Ok(false)
        }
    }
}

fn check_assessment_authority_fields(
    db: &rusqlite::Connection,
    actor: &str,
    work: &str,
    persona_revision: i64,
    work_reference: Option<&str>,
) -> Result<()> {
    let persona = store::required(db, "persona", actor)?;
    let work_rec = store::required(db, "work", work)?;
    let work_changed = work_reference != Some(work_rec.reference.handle().as_str());
    if persona.reference.revision != persona_revision || work_changed {
        return Err(failure(
            "The activity or character configuration changed during this comparison",
        ));
    }
    if store::stopped(db, work, actor)?.is_some() || crate::process_control::signal().is_some() {
        return Err(failure("The comparison was stopped"));
    }
    Ok(())
}

fn assessment_authority(db: &rusqlite::Connection, source: &Snapshot) -> Result<()> {
    check_assessment_authority_fields(
        db,
        &source.actor,
        &source.work,
        source.persona_revision,
        snapshot_work_reference(&source.data),
    )
}

const ASSESSMENT_SHARED_KEYS: &[&str] = &["output_meanings", "situation", "resources"];

/// Render an assessment arm's ordered JSON data byte-for-byte identically to
/// `super::assessment::render_arm_data`, returning the byte offset right before
/// `"character"` (or the first arm-specific key) for cross-arm KV cache reuse.
fn render_arm_data_with_split(data: &Value, order: &[String]) -> Result<(String, Option<usize>)> {
    if order.is_empty() {
        return Ok((serde_json::to_string(data)?, None));
    }
    let fields = data
        .as_object()
        .ok_or_else(|| failure("assessment arm data is not an object"))?;
    let mut remaining: BTreeSet<&str> = fields.keys().map(String::as_str).collect();
    let mut out: Vec<u8> = Vec::with_capacity(4096);
    out.push(b'{');
    let mut split_offset: Option<usize> = None;
    for (idx, name) in order.iter().enumerate() {
        if !remaining.remove(name.as_str()) {
            return Err(failure(
                "ordered JSON field list has an unknown or duplicate field",
            ));
        }
        if idx > 0 {
            out.push(b',');
        }
        if split_offset.is_none()
            && (name == "character" || !ASSESSMENT_SHARED_KEYS.contains(&name.as_str()))
        {
            split_offset = Some(out.len());
        }
        serde_json::to_writer(&mut out, name)?;
        out.push(b':');
        serde_json::to_writer(&mut out, &fields[name])?;
    }
    if !remaining.is_empty() {
        return Err(failure("ordered JSON field list omits fields"));
    }
    out.push(b'}');
    let rendered =
        String::from_utf8(out).map_err(|_| failure("rendered assessment JSON invalid UTF-8"))?;
    Ok((rendered, split_offset))
}

async fn assess(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: &str,
    op: &Operation,
) -> Result<Value> {
    let mut store = AsyncStore::open(root).await?;
    let input: tools::AssessModel = serde_json::from_value(op.input.clone())?;
    let operation = &op.id;
    let contract = FeatureContract::standard();
    let assessment_id = super::id("assessment")?;
    let schema = super::assessment::schema();
    let (source, persona, subject, old, new, kind, control_params, cases) = {
        let actor_owned = actor.to_owned();
        let work_owned = work.to_owned();
        let inv_owned = invocation.to_owned();
        let op_owned = op.clone();
        let input_for_setup = input.clone();
        store
            .retry_busy(move |s| -> Result<_> {
                let source = super::assessment::dispatch_source(
                    &s.db,
                    &actor_owned,
                    &work_owned,
                    &inv_owned,
                    &op_owned,
                )?;
                let persona = source_persona(&s.db, &source)?;
                let subject =
                    super::assessment::Subject::resolve(&s.db, &persona, &input_for_setup)?;
                let old = context::model(&s.db, &persona)?;
                let new = subject
                    .candidate()
                    .map(|record| {
                        let digest = record.body["model"]
                            .as_str()
                            .ok_or_else(|| failure("Candidate missing model"))?;
                        store::object::<ModelPackage>(&s.db, digest)
                    })
                    .transpose()?;
                let kind = subject.kind();
                let control_params = super::assessment::control::matched_control_params(&persona)?;
                let cases = input_for_setup
                    .probes
                    .iter()
                    .map(|probe| subject.prepare(&s.db, &persona, probe))
                    .collect::<Result<Vec<_>>>()?;
                Ok((
                    source,
                    persona,
                    subject,
                    old,
                    new,
                    kind,
                    control_params,
                    cases,
                ))
            })
            .await?
    };
    let schema_digest = {
        let schema_for_tx = schema.clone();
        store
            .retry_busy_tx(move |db| store::put(db, &schema_for_tx))
            .await?
    };
    let mut observations = Vec::new();
    let mut interrupted = None;
    struct PreparedArmMeta {
        call: String,
        expected_prompt: String,
        arm: Value,
    }
    for (case_index, (probe, case)) in input.probes.iter().zip(cases).enumerate() {
        let images = {
            let case_images = case.images.clone();
            store
                .retry_busy(move |s| context::retained_images(&s.db, &case_images))
                .await?
        };
        let image_audit: Vec<_> = images.iter().map(provider::ImageInput::audit).collect();
        let fixed = json!({"situation":case.scenario,"resources":case.resources,"output_meanings":contract.outputs});
        let matched_body = json!({
            "data": fixed,
            "instructions": super::assessment::INSTRUCTIONS,
            "appraisal": case.appraisal,
            "replay_projection": super::assessment::REPLAY_PROJECTION,
            "output_schema": format!("object:{schema_digest}"),
            "image_blobs": case.images,
            "image_audit": image_audit,
            "provider_model": persona.provider.model,
            "reasoning_effort": persona.provider.effort,
            "tool_specs": control_params["tool_specs"],
            "tool_specs_digest": control_params["tool_specs_digest"],
            "temperature": control_params["temperature"],
            "presence_penalty": control_params["presence_penalty"],
            "seed": control_params["seed"],
            "configuration_sha256": control_params["configuration_sha256"],
        });
        let (matched, auth_err) = {
            let source_for_tx = source.clone();
            store
                .retry_busy_tx(move |db| {
                    let matched = store::put(db, &matched_body)?;
                    let auth_err = assessment_authority(db, &source_for_tx)
                        .err()
                        .map(|e| sanitize_user_facing_error_for_db(db, &e.to_string()));
                    Ok((matched, auth_err))
                })
                .await?
        };
        let conditions = subject.arms(probe.include_no_character)?;
        let (assignments, unblinding) = super::assessment::control::blind_arm_presentation(
            &assessment_id,
            case_index,
            conditions,
        );
        let mut arms = Vec::new();
        if let Some(err_msg) = auth_err {
            interrupted = Some(err_msg);
            observations.push(json!({
                "probe": probe,
                "origin": case.origin,
                "matched_input": format!("object:{matched}"),
                "image_count": case.images.len(),
                "unblinding": unblinding,
                "arms": arms,
            }));
            break;
        }
        let mut prepared_metas = Vec::with_capacity(assignments.len());
        let mut arm_snapshots = Vec::with_capacity(assignments.len());
        let mut arm_requests = Vec::with_capacity(assignments.len());
        for assignment in assignments {
            let condition = assignment.condition;
            let blind_label = assignment.label;
            let name = condition.name();
            let package = condition.package(&old, new.as_ref())?;
            let numbers = case.numerics(condition, &contract, package)?;
            let model = package.map(|p| p.digest().map_err(failure)).transpose()?;
            let data = numbers.data(&fixed);
            let data_order = super::assessment::arm_data_order(&data);
            let call = super::id("probe")?;
            let prefix = super::assessment::INSTRUCTIONS;
            let (rendered_data, arm_split) = render_arm_data_with_split(&data, &data_order)?;
            let prompt = format!("{prefix}{rendered_data}");
            let stable_user_prefix_bytes = arm_split.and_then(|rel| {
                let split = prefix.len().checked_add(rel)?;
                (split > prefix.len() && split < prompt.len() && prompt.is_char_boundary(split))
                    .then_some(split)
            });
            let expected_prompt = crate::store::sha256_bytes(prompt.as_bytes());
            // Keep blind arm input free of unblinding metadata and arm labels.
            let snapshot_body = json!({"purpose":"isolated_character_assessment","source_invocation":invocation,
                "source_operation":operation,"comparison_kind":kind,"active_model":persona.model,
                "candidate":input.candidate,"arm":name,"model":model,"prompt":prompt,"data":data,
                "data_order":data_order,
                "matched_input":format!("object:{matched}"),"image_blobs":case.images,"origin":case.origin});
            let request = provider::ProviderRequest {
                prompt,
                reusable_prefix_bytes: Some(prefix.len()),
                stable_user_prefix_bytes,
                user_checkpoint_boundaries: Vec::new(),
                input_history: None,
                images: images.clone(),
                output_schema: schema.clone(),
                invocation_id: call.clone(),
                max_output_tokens_cap: Some(2_048),
            };
            let arm = json!({
                "blind_label": blind_label,
                "arm": name,
                "model": model,
                "evaluation": numbers.evaluation,
                "invocation": call,
            });
            arm_snapshots.push((call.clone(), snapshot_body));
            prepared_metas.push(PreparedArmMeta {
                call,
                expected_prompt,
                arm,
            });
            arm_requests.push(request);
        }
        {
            let work_owned = work.to_owned();
            let actor_owned = actor.to_owned();
            store
                .retry_busy_tx(move |db| {
                    let ts = now();
                    for (call, snapshot_body) in &arm_snapshots {
                        let snapshot = store::put(db, snapshot_body)?;
                        db.execute(
                            "INSERT INTO invocations VALUES(?1,?2,?3,'probe_prepared',?4,NULL,NULL,?5,?5)",
                            params![call, &work_owned, &actor_owned, snapshot, ts],
                        )?;
                    }
                    Ok(())
                })
                .await?;
        }
        // Run independent comparison arms concurrently so multi-arm assessments
        // pipeline and reuse the shared KV/prompt-cache prefix across arms.
        let mut arm_tasks = tokio::task::JoinSet::new();
        let mut task_indices: std::collections::HashMap<tokio::task::Id, usize> =
            std::collections::HashMap::with_capacity(arm_requests.len());
        for (idx, request) in arm_requests.into_iter().enumerate() {
            let root_owned = root.to_owned();
            let work_owned = work.to_owned();
            let actor_owned = actor.to_owned();
            let provider_settings = persona.provider.clone();
            let handle = arm_tasks.spawn(async move {
                invoke(
                    &root_owned,
                    &work_owned,
                    &actor_owned,
                    provider_settings,
                    request,
                    true,
                )
                .await
            });
            task_indices.insert(handle.id(), idx);
        }
        let mut outcomes: Vec<Option<Result<provider::ProviderOutput>>> =
            (0..prepared_metas.len()).map(|_| None).collect();
        while let Some(joined) = arm_tasks.join_next_with_id().await {
            match joined {
                Ok((id, outcome)) => {
                    if let Some(idx) = task_indices.remove(&id) {
                        outcomes[idx] = Some(outcome);
                    }
                }
                Err(join_err) => {
                    if let Some(idx) = task_indices.remove(&join_err.id()) {
                        outcomes[idx] = Some(Err(failure(format!(
                            "comparison arm task panicked or aborted: {join_err}"
                        ))));
                    }
                }
            }
        }
        let mut arm_results: Vec<(String, Value, Option<String>)> =
            Vec::with_capacity(prepared_metas.len());
        for (mut meta, outcome_opt) in prepared_metas.into_iter().zip(outcomes.into_iter()) {
            let outcome = outcome_opt.unwrap_or_else(|| {
                Err(failure("comparison arm produced no outcome"))
            });
            let valid = match outcome {
                Ok(output) => {
                    meta.arm["reported_model"] = json!(output.reported_model);
                    meta.arm["wire_sha256"] = json!(output.attempt.audit.request_sha256);
                    if !output.attempt.response_completed
                        || output.attempt.audit.prompt_sha256 != meta.expected_prompt
                        || output.attempt.audit.image_inputs != image_audit
                    {
                        Err(failure("The completed comparison receipt differs from the prepared prompt or images"))
                    } else {
                        super::assessment::response(output.response.as_bytes())
                    }
                }
                Err(error) => Err(error),
            };
            let error = match valid {
                Ok(response) => {
                    meta.arm["response"] = response;
                    None
                }
                Err(error) => Some(sanitize_user_facing_error(&error.to_string())),
            };
            arm_results.push((meta.call, meta.arm, error));
        }
        let arm_results = store
            .retry_busy_tx(move |db| {
                let mut results = arm_results.clone();
                let ts = now();
                for (call, arm, error) in &mut results {
                    if let Some(reason) = error.as_deref() {
                        let safe_reason = sanitize_user_facing_error_for_db(db, reason);
                        db.execute(
                            "UPDATE invocations SET state=CASE state WHEN 'probe_complete' THEN 'probe_invalid'
                             WHEN 'probe_prepared' THEN 'abandoned_preparation'
                             WHEN 'probe_dispatched' THEN 'uncertain' ELSE state END, updated=?2 WHERE id=?1",
                            params![call.as_str(), ts],
                        )?;
                        arm["error"] = json!(&safe_reason);
                        *error = Some(safe_reason);
                    }
                    let (state, receipt, response): (String, Option<String>, Option<String>) =
                        db.query_row(
                            "SELECT state,receipt,response FROM invocations WHERE id=?1",
                            [call.as_str()],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )?;
                    arm["state"] = json!(state);
                    arm["receipt"] = json!(receipt.map(|v| format!("object:{v}")));
                    arm["returned_bytes"] = json!(response.map(|v| format!("object:{v}")));
                }
                Ok(results)
            })
            .await?;
        let mut errored_calls = Vec::new();
        for (call, arm, error) in arm_results {
            if error.is_some() {
                errored_calls.push(call);
                if interrupted.is_none() {
                    interrupted = error;
                }
            }
            arms.push(arm);
        }
        remove_live_progress_batch_async(&store.root, errored_calls).await;
        observations.push(json!({
            "probe": probe,
            "origin": case.origin,
            "matched_input": format!("object:{matched}"),
            "image_count": case.images.len(),
            "unblinding": unblinding,
            "arms": arms,
        }));
        if interrupted.is_some() {
            break;
        }
    }
    let actor_owned = actor.to_owned();
    let inv_owned = invocation.to_owned();
    let operation_owned = operation.clone();
    let candidate = input.candidate;
    let probes_len = input.probes.len();
    let active_model = persona.model;
    store
        .retry_busy_tx(move |db| {
            let final_interrupted = interrupted.clone().or_else(|| {
                assessment_authority(db, &source)
                    .err()
                    .map(|e| sanitize_user_facing_error_for_db(db, &e.to_string()))
            });
            let completed = final_interrupted.is_none() && observations.len() == probes_len;
            let body = json!({
                "owner": actor_owned,
                "candidate": candidate,
                "predecessor": active_model,
                "completed": completed,
                "format": "matched-behavior-v3",
                "source_operation": operation_owned,
                "comparison_kind": kind,
                "active_model": active_model,
                "interruption": final_interrupted,
                "observations": observations,
                "meaning": "Isolated hypothetical choices under matched inputs. A live outcome and its interpretation require their own evidence.",
            });
            let r = store::write(db, "assessment", &assessment_id, 0, &body, Some(&inv_owned))?;
            Ok(json!({"assessment":r.handle(),"success":completed,"result":body}))
        })
        .await
}

async fn external(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: &str,
    op: &Operation,
) -> Result<Value> {
    if op.tool == "persona.assess" {
        return assess(root, work, actor, invocation, op).await;
    }
    let mut store = AsyncStore::open(root).await?;
    let cfg = store.retry_busy(|s| config(s)).await?;
    match op.tool.as_str() {
        "command.install" => {
            let input = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            super::commands::install(
                root,
                actor,
                Some(invocation),
                &input,
                None,
                move || control_observation(&raw_store, work, actor).is_some(),
            )
            .await
        }
        "command.run" => {
            let input = serde_json::from_value(op.input.clone())?;
            let origin = super::commands::Origin {
                actor,
                work: Some(work),
                invocation: Some(invocation),
                operation: Some(&op.id),
            };
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            super::commands::run(root, origin, &input, move || {
                control_observation(&raw_store, work, actor).is_some()
            })
            .await
        }
        "command.local" => {
            let input: super::commands::local::Run = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let (root, work, actor, call, operation) = (
                root.to_owned(),
                work.to_owned(),
                actor.to_owned(),
                invocation.to_owned(),
                op.id.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let directory = if input.effective_directory()
                    == super::commands::local::Directory::Workspace
                {
                    let source = source_snapshot(&raw_store.db, &call)?;
                    PathBuf::from(source.data["host_working_directory"].as_str().ok_or_else(
                        || failure("The admitted decision did not name a shared working directory"),
                    )?)
                } else {
                    cfg.working_directory
                };
                let origin = super::commands::Origin {
                    actor: &actor,
                    work: Some(&work),
                    invocation: Some(&call),
                    operation: Some(&operation),
                };
                super::commands::local::run(&root, &directory, origin, input, || {
                    control_observation(&raw_store, &work, &actor).is_some()
                })
            })
            .await?
        }
        "geometry.install" => {
            let input = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            super::geometry::install(root, actor, Some(invocation), &input, move || {
                control_observation(&raw_store, work, actor).is_some()
            })
            .await
        }
        "geometry.render" => {
            let input = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            match super::geometry::render_for(root, Some(actor), &input, move || {
                control_observation(&raw_store, work, actor).is_some()
            })
            .await
            {
                Ok(result) => Ok(result),
                Err(error) => Ok(json!({
                    "success": false,
                    "source": input.reference,
                    "companions": input.companions,
                    "parameters": input.parameters,
                    "error": sanitize_user_facing_error(&error.to_string()),
                })),
            }
        }
        "geometry.profile_stl" => {
            let input = serde_json::from_value(op.input.clone())?;
            super::geometry::profile::run(root, input, actor, Some(work), Some(invocation)).await
        }
        "geometry.inspect_stl" => {
            let input: super::geometry::Inspect = serde_json::from_value(op.input.clone())?;
            super::geometry::inspect_for(root, Some(actor), input).await
        }
        "workspace.list" => {
            let page: tools::ListDirectory = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let call = invocation.to_owned();
            tokio::task::spawn_blocking(move || {
                let source = source_snapshot(&raw_store.db, &call)?;
                let directory = source.data["host_working_directory"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or(cfg.working_directory);
                super::workspace::list(
                    &directory,
                    &page.directory,
                    page.offset,
                    page.page_size,
                    page.recursive,
                    page.max_depth,
                    page.include_hidden,
                )
            })
            .await?
        }
        "workspace.write" => {
            let input: tools::WorkspaceWrite = serde_json::from_value(op.input.clone())?;
            let path = super::workspace::normalize_relative_path(&input.path)?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let call = invocation.to_owned();
            tokio::task::spawn_blocking(move || {
                let source = source_snapshot(&raw_store.db, &call)?;
                let directory = source.data["host_working_directory"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or(cfg.working_directory);
                super::workspace::write_file(
                    &raw_store.db,
                    &directory,
                    &path,
                    &input.text,
                    input.overwrite,
                    input.expected_sha256.as_deref(),
                )
            })
            .await?
        }
        "workspace.edit" => {
            let input: tools::WorkspaceEdit = serde_json::from_value(op.input.clone())?;
            let path = super::workspace::normalize_relative_path(&input.path)?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let call = invocation.to_owned();
            tokio::task::spawn_blocking(move || {
                let source = source_snapshot(&raw_store.db, &call)?;
                let directory = source.data["host_working_directory"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or(cfg.working_directory);
                super::workspace::edit_file(
                    &raw_store.db,
                    &directory,
                    &path,
                    &input.old_text,
                    &input.new_text,
                    input.replace_all,
                    input.expected_sha256.as_deref(),
                )
            })
            .await?
        }
        "workspace.find" => {
            let input: tools::WorkspaceFind = serde_json::from_value(op.input.clone())?;
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let call = invocation.to_owned();
            tokio::task::spawn_blocking(move || {
                let source = source_snapshot(&raw_store.db, &call)?;
                let directory = source.data["host_working_directory"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or(cfg.working_directory);
                super::workspace::find_text(
                    &directory,
                    &input.query,
                    input.regex,
                    input.path_prefix.as_deref(),
                    input.include_hidden,
                    input.max_matches,
                )
            })
            .await?
        }
        "workspace.open" => {
            let _: super::workspace::open::Open = serde_json::from_value(op.input.clone())?;
            let call_for_dir = invocation.to_owned();
            let directory = store
                .retry_busy(move |s| -> Result<PathBuf> {
                    let source = source_snapshot(&s.db, &call_for_dir)?;
                    Ok(PathBuf::from(
                        source.data["host_working_directory"]
                            .as_str()
                            .ok_or_else(|| {
                                failure(
                                    "The admitted decision did not name a shared working directory",
                                )
                            })?,
                    ))
                })
                .await?;
            let input_json = op.input.clone();
            let (work_owned, actor_owned, call_owned, operation_owned) = (
                work.to_owned(),
                actor.to_owned(),
                invocation.to_owned(),
                op.id.clone(),
            );
            store
                .retry_busy_write(move |s| {
                    let input: super::workspace::open::Open =
                        serde_json::from_value(input_json.clone())?;
                    super::workspace::open::capture(
                        s,
                        &directory,
                        &work_owned,
                        &actor_owned,
                        &call_owned,
                        &operation_owned,
                        input,
                    )
                })
                .await
        }
        "compute.inspect" => {
            let input: tools::InspectProgram = serde_json::from_value(op.input.clone())?;
            let prog_ref = input.program.clone();
            let program = store
                .retry_busy(move |s| super::workspace::program(&s.db, &prog_ref))
                .await?;
            let format = program.format();
            let size = program.bytes.len();
            let interface = tokio::task::spawn_blocking(move || {
                crate::computation::module_interface(&program.bytes)
            })
            .await?
            .map_err(failure)?;
            Ok(json!({
                "program": input.program,
                "source": program.source,
                "format": format,
                "bytes": size,
                "engine": crate::computation::engine_revision(),
                "imports": interface.imports,
                "exports": interface.exports,
                "declares_compute_interface": interface.compute_exports && interface.imports.is_empty(),
                "executed": false,
            }))
        }
        "compute.run" => {
            let input: tools::Compute = serde_json::from_value(op.input.clone())?;
            let prog_ref = input.program.clone();
            let program = store
                .retry_busy(move |s| super::workspace::program(&s.db, &prog_ref))
                .await?;
            let evidence = json!({
                "format": program.format(),
                "source": program.source,
                "bytes": program.bytes.len(),
                "profile": crate::computation::PROFILE,
                "arch": std::env::consts::ARCH,
                "os": std::env::consts::OS,
                "input_sha256": crate::store::sha256_bytes(input.input.as_bytes()),
                "input_bytes": input.input.len(),
            });
            store.ensure_open().await?;
            let raw_store = store.take_for_blocking().expect("ensure_open populated inner");
            let outcome = super::workspace::compute(program, input.input, move || {
                control_observation(&raw_store, work, actor).is_some()
            })
            .await?;
            Ok(json!({
                "program": input.program,
                "engine": crate::computation::engine_revision(),
                "execution": evidence,
                "outcome": outcome,
            }))
        }
        "asset.import" => {
            let input: tools::Import = serde_json::from_value(op.input.clone())?;
            let call_for_read = invocation.to_owned();
            let host_path = input.host_path.clone();
            let (path, bytes, blob) = store
                .retry_busy(move |s| -> Result<_> {
                    let source = source_snapshot(&s.db, &call_for_read)?;
                    let directory = source.data["host_working_directory"]
                        .as_str()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| cfg.working_directory.clone());
                    let (path, bytes) = super::workspace::read_file(&directory, &host_path)?;
                    let live_secrets =
                        crate::secret_hygiene::collect_live_secrets_for_db(&s.db, &[]);
                    let scan =
                        crate::secret_hygiene::scan_bytes(&host_path, &bytes, &live_secrets);
                    if !scan.is_clean() {
                        return Err(failure(scan.format_block_error(
                            "asset.import",
                            "Remove or redact credentials from the host file before importing into the shared asset vault.",
                        )));
                    }
                    let blob = crate::store::sha256_bytes(&bytes);
                    Ok((path, bytes, blob))
                })
                .await?;
            let (actor_owned, call_owned, operation_owned) =
                (actor.to_owned(), invocation.to_owned(), op.id.clone());
            store
                .retry_busy_tx(move |db| {
                    store::put_prehashed_bytes(db, &blob, "application/octet-stream", &bytes)?;
                    db.execute_batch("SAVEPOINT import_metadata")?;
                    let saved = operations::save_asset(
                        db,
                        &actor_owned,
                        &call_owned,
                        &operation_owned,
                        &input.path,
                        input.base.as_deref(),
                        &blob,
                        &input.cues,
                        &input.qualifications,
                        input.resource.as_ref(),
                        input.pegboard.as_ref(),
                    );
                    if saved.is_err() {
                        db.execute_batch("ROLLBACK TO import_metadata")?;
                    }
                    db.execute_batch("RELEASE import_metadata")?;
                    // A stale metadata base cannot erase the already observed read.
                    match saved {
                        Ok(asset) => {
                            let mut result = json!({"reference":asset.handle(),"blob":blob,"bytes":bytes.len(),"source":path});
                            if let Some(other) =
                                super::discovery::other_registrations(db, &blob, &asset.id)?
                            {
                                result["existing_content"] = other;
                            }
                            Ok(result)
                        }
                        Err(error) => Ok(json!({"retained_blob":format!("object:{blob}"),"bytes":bytes.len(),"source":path,"asset_update_failed":sanitize_user_facing_error_for_db(db,&error.to_string())})),
                    }
                })
                .await
        }
        "image.render_svg" => {
            let x: tools::RenderSvg = serde_json::from_value(op.input.clone())?;
            let ref_owned = x.reference.clone();
            let (source, bytes) = store
                .retry_busy(move |s| -> Result<_> {
                    let asset = store::exact(&s.db, &ref_owned)?;
                    let source = asset.body["blob"]
                        .as_str()
                        .ok_or_else(|| failure("Missing SVG source bytes"))?
                        .to_owned();
                    let bytes = store::bytes(&s.db, &source)?;
                    Ok((source, bytes))
                })
                .await?;
            let (png, blob, width, height, omitted, source_width, source_height, scale, downscaled) =
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let image = crate::vector_preview::render(&bytes, 1.0, None).map_err(failure)?;
                    let png = image.pixels.encode_png()?;
                    let blob = crate::store::sha256_bytes(&png);
                    Ok((
                        png,
                        blob,
                        image.pixels.width(),
                        image.pixels.height(),
                        image.omitted_external_images,
                        image.source_width,
                        image.source_height,
                        image.scale,
                        image.downscaled,
                    ))
                })
                .await??;
            let png_len = png.len();
            let blob_for_tx = blob.clone();
            store
                .retry_busy_tx(move |db| {
                    store::put_prehashed_bytes(db, &blob_for_tx, "image/png", &png)
                })
                .await?;
            Ok(json!({
                "reference": format!("object:{blob}"),
                "source": x.reference,
                "source_bytes": format!("object:{source}"),
                "renderer": "resvg 0.45.1",
                "width": width,
                "height": height,
                "source_width": source_width,
                "source_height": source_height,
                "scale": scale,
                "downscaled": downscaled,
                "omitted_external_images": omitted,
                "image_blob": blob,
                "mime": "image/png",
                "bytes": png_len,
            }))
        }
        "image.read" => {
            let input: tools::ImageRead = serde_json::from_value(op.input.clone())?;
            let call_for_read = invocation.to_owned();
            let read_path = input.path.clone();
            let (path, bytes, mime, blob) = store
                .retry_busy(move |s| -> Result<_> {
                    let source = source_snapshot(&s.db, &call_for_read)?;
                    let directory = source.data["host_working_directory"]
                        .as_str()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| cfg.working_directory.clone());
                    let (path, bytes) = super::workspace::read_file(&directory, &read_path)?;
                    let mime = context::image_media(&bytes).ok_or_else(|| {
                        failure("unsupported image bytes: PNG, JPEG, GIF or WebP required")
                    })?;
                    let blob = crate::store::sha256_bytes(&bytes);
                    Ok((path, bytes, mime, blob))
                })
                .await?;
            let byte_len = bytes.len();
            let blob_for_tx = blob.clone();
            store
                .retry_busy_tx(move |db| store::put_prehashed_bytes(db, &blob_for_tx, mime, &bytes))
                .await?;
            Ok(
                json!({"path":path,"reference":format!("object:{blob}"),"image_blob":blob,"mime":mime,"bytes":byte_len,"next_context":"Exact captured bytes are supplied as image input. Select reference in next_context.references to keep this image in later decisions without recapturing its host file."}),
            )
        }
        _ => Err(failure("unrecognized external effect")),
    }
}

async fn bundle_project(
    root: &Path,
    work: &str,
    actor: &str,
    call: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let selection = serde_json::from_value(input)?;
    let root = root.to_owned();
    let work = work.to_owned();
    let actor = actor.to_owned();
    let call = call.to_owned();
    let capture = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = Store::open(&root)?;
        let source = source_snapshot(&store.db, &call)?;
        let directory = PathBuf::from(
            source.data["host_working_directory"]
                .as_str()
                .ok_or_else(|| {
                    failure("The admitted decision did not name a shared working directory")
                })?,
        );
        let mut polled = None::<std::time::Instant>;
        super::workspace::bundle::capture(&directory, selection, || {
            if polled.is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(100)) {
                return false;
            }
            polled = Some(std::time::Instant::now());
            control_observation(&store, &work, &actor).is_some()
        })
    })
    .await??;
    let receipt = capture.receipt();
    Ok((receipt, Some(ReturnedFile::ProjectZip(capture))))
}

const WEB_CACHE_TTL_SECONDS: i64 = 900;

#[derive(Clone)]
enum SingleflightOutcome {
    Cached,
    FailureReceipt {
        receipt: Value,
        actor: String,
        observed_at: i64,
    },
    Aborted,
}

struct SingleflightSlot {
    notify: Arc<tokio::sync::Notify>,
    outcome: std::sync::Mutex<Option<SingleflightOutcome>>,
}

type WebSingleflightKey = (PathBuf, String, String, String);

static WEB_SINGLEFLIGHT: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<WebSingleflightKey, Arc<SingleflightSlot>>>,
> = std::sync::OnceLock::new();

struct SingleflightLeaderGuard {
    key: WebSingleflightKey,
    slot: Arc<SingleflightSlot>,
}

impl SingleflightLeaderGuard {
    fn finish(self, outcome: SingleflightOutcome) {
        {
            let mut guard = self.slot.outcome.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(outcome);
            }
        }
    }
}

impl Drop for SingleflightLeaderGuard {
    fn drop(&mut self) {
        if let Some(map) = WEB_SINGLEFLIGHT.get() {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.slot))
            {
                guard.remove(&self.key);
            }
        }
        {
            let mut guard = self.slot.outcome.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(SingleflightOutcome::Aborted);
            }
        }
        self.slot.notify.notify_waiters();
    }
}

enum SingleflightClaim {
    Leader(SingleflightLeaderGuard),
    Wait(Arc<SingleflightSlot>),
}

fn claim_web_singleflight(key: WebSingleflightKey) -> SingleflightClaim {
    let map =
        WEB_SINGLEFLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return SingleflightClaim::Wait(Arc::clone(existing));
    }
    let slot = Arc::new(SingleflightSlot {
        notify: Arc::new(tokio::sync::Notify::new()),
        outcome: std::sync::Mutex::new(None),
    });
    guard.insert(key.clone(), Arc::clone(&slot));
    SingleflightClaim::Leader(SingleflightLeaderGuard { key, slot })
}

fn should_cache_web_receipt(tool: &str, receipt: &Value) -> bool {
    match tool {
        "web.search" => super::web_search::is_cacheable_receipt(receipt),
        "web.fetch" | "web.browse" => receipt["success"] == true,
        _ => receipt["success"] == true,
    }
}

fn lookup_cached_web_receipt(
    db: &rusqlite::Connection,
    work: &str,
    tool: &str,
    cache_key: &str,
) -> Result<Option<Value>> {
    let min_stored_at = now().saturating_sub(WEB_CACHE_TTL_SECONDS);
    let Some(entry) = store::get_web_cache(db, work, tool, cache_key, min_stored_at)? else {
        return Ok(None);
    };
    let Ok(mut cached) = store::object::<Value>(db, &entry.receipt_digest) else {
        return Ok(None);
    };
    if !should_cache_web_receipt(tool, &cached) {
        return Ok(None);
    }
    if let Some(obj) = cached.as_object_mut() {
        obj.insert("cached".into(), json!(true));
        obj.insert("cached_from_actor".into(), json!(entry.actor));
        obj.insert("original_observed_at".into(), json!(entry.stored_at));
    }
    Ok(Some(cached))
}

async fn lookup_web_cache_async(
    root: &Path,
    work: &str,
    tool: &str,
    cache_key: &str,
) -> Result<Option<Value>> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 1..=MAX_ATTEMPTS {
        let root_owned = root.to_path_buf();
        let work_owned = work.to_owned();
        let tool_owned = tool.to_owned();
        let key_owned = cache_key.to_owned();
        let res = tokio::task::spawn_blocking(move || {
            let db = store::open_inspection(&root_owned)?;
            lookup_cached_web_receipt(&db, &work_owned, &tool_owned, &key_owned)
        })
        .await
        .map_err(|e| failure(format!("blocking web cache lookup task panicked: {e}")))?;
        match res {
            Ok(val) => return Ok(val),
            Err(err) if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS => {
                drop(err);
                tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

async fn persist_web_cache_entry(
    root: &Path,
    work: &str,
    actor: &str,
    tool: &str,
    cache_key: &str,
    receipt: Value,
    file: Option<ReturnedFile>,
) -> Result<Value> {
    let prepared_file = match file {
        Some(returned) => {
            let prepared = tokio::task::spawn_blocking(move || returned.prepare())
                .await
                .map_err(|e| failure(format!("blocking returned file hash task panicked: {e}")))??;
            Some(prepared)
        }
        None => None,
    };
    let mut store = AsyncStore::open(root).await?;
    let work_owned = work.to_owned();
    let tool_owned = tool.to_owned();
    let key_owned = cache_key.to_owned();
    let actor_owned = actor.to_owned();
    store
        .retry_busy_tx(move |db| {
            let mut attempt_receipt = receipt.clone();
            if let Some(returned) = prepared_file.as_ref() {
                returned.retain(db, &mut attempt_receipt)?;
            }
            let receipt_digest = store::put(db, &attempt_receipt)?;
            store::put_web_cache(
                db,
                &work_owned,
                &tool_owned,
                &key_owned,
                &receipt_digest,
                &actor_owned,
                now(),
            )?;
            Ok(attempt_receipt)
        })
        .await
}

async fn persist_returned_file_for_receipt(
    root: &Path,
    receipt: Value,
    file: ReturnedFile,
) -> Result<Value> {
    let prepared = tokio::task::spawn_blocking(move || file.prepare())
        .await
        .map_err(|e| failure(format!("blocking returned file hash task panicked: {e}")))??;
    let mut store = AsyncStore::open(root).await?;
    store
        .retry_busy_tx(move |db| {
            let mut attempt_receipt = receipt.clone();
            prepared.retain(db, &mut attempt_receipt)?;
            Ok(attempt_receipt)
        })
        .await
}

async fn run_cached_web_effect<F, Fut>(
    root: &Path,
    work: &str,
    actor: &str,
    tool: &str,
    cache_key: Option<String>,
    bypass_read: bool,
    execute: F,
) -> Result<(Value, Option<ReturnedFile>)>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(Value, Option<ReturnedFile>)>>,
{
    let Some(key) = cache_key else {
        return execute().await;
    };
    if bypass_read {
        let (receipt, file) = execute().await?;
        if should_cache_web_receipt(tool, &receipt) {
            let retained =
                persist_web_cache_entry(root, work, actor, tool, &key, receipt, file).await?;
            return Ok((retained, None));
        }
        return Ok((receipt, file));
    }
    let sf_key = (
        root.to_path_buf(),
        work.to_owned(),
        tool.to_owned(),
        key.clone(),
    );
    let mut execute = Some(execute);
    loop {
        if control_stopped_async(root, work, actor).await {
            return Err(failure("Operation interrupted by workspace control"));
        }
        if let Some(cached) = lookup_web_cache_async(root, work, tool, &key).await? {
            return Ok((cached, None));
        }
        match claim_web_singleflight(sf_key.clone()) {
            SingleflightClaim::Leader(leader_guard) => {
                if let Some(cached) = lookup_web_cache_async(root, work, tool, &key).await? {
                    leader_guard.finish(SingleflightOutcome::Cached);
                    return Ok((cached, None));
                }
                let run = execute.take().expect("web effect executes once");
                // Do NOT hold any SQLite connection across 30-90s network/browser I/O.
                let (receipt, file) = run().await?;
                if should_cache_web_receipt(tool, &receipt) {
                    let retained_receipt =
                        persist_web_cache_entry(root, work, actor, tool, &key, receipt, file)
                            .await?;
                    leader_guard.finish(SingleflightOutcome::Cached);
                    return Ok((retained_receipt, None));
                }
                if receipt["failure"].as_str() == Some("cancelled") {
                    leader_guard.finish(SingleflightOutcome::Aborted);
                    return Ok((receipt, file));
                }
                let final_receipt = match file {
                    Some(returned) => {
                        persist_returned_file_for_receipt(root, receipt, returned).await?
                    }
                    None => receipt,
                };
                leader_guard.finish(SingleflightOutcome::FailureReceipt {
                    receipt: final_receipt.clone(),
                    actor: actor.to_owned(),
                    observed_at: now(),
                });
                return Ok((final_receipt, None));
            }
            SingleflightClaim::Wait(slot) => {
                let outcome = loop {
                    let notified = slot.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if let Some(outcome) = slot
                        .outcome
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                    {
                        break outcome;
                    }
                    tokio::select! {
                        _ = &mut notified => {}
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if control_stopped_async(root, work, actor).await {
                                return Err(failure("Operation interrupted by workspace control"));
                            }
                        }
                    }
                };
                match outcome {
                    SingleflightOutcome::Cached | SingleflightOutcome::Aborted => continue,
                    SingleflightOutcome::FailureReceipt {
                        mut receipt,
                        actor: from_actor,
                        observed_at,
                    } => {
                        if let Some(obj) = receipt.as_object_mut() {
                            obj.insert("coalesced".into(), json!(true));
                            obj.insert("coalesced_from_actor".into(), json!(from_actor));
                            obj.insert("original_observed_at".into(), json!(observed_at));
                        }
                        return Ok((receipt, None));
                    }
                }
            }
        }
    }
}

async fn working_directory_async(root: &Path) -> Option<PathBuf> {
    let root_owned = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        store::open_inspection(&root_owned)
            .ok()
            .and_then(|db| store::required(&db, "config", "runtime").ok())
            .and_then(|record| serde_json::from_value::<Config>(record.body).ok())
            .map(|c| c.working_directory)
    })
    .await
    .ok()
    .flatten()
}

async fn fetch_source(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let mut parsed: super::web::Fetch = serde_json::from_value(input)?;
    let bypass_read = parsed.fresh;
    parsed.fresh = false;
    let key = super::web::cache_key(&parsed);
    parsed.fresh = bypass_read;
    run_cached_web_effect(
        root,
        work,
        actor,
        "web.fetch",
        key,
        bypass_read,
        || async move {
            let (receipt, body) =
                super::web::fetch(parsed, || control_stopped_async(root, work, actor)).await?;
            Ok((receipt, body.map(ReturnedFile::Web)))
        },
    )
    .await
}

async fn search_web(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let mut parsed: super::web_search::Search = serde_json::from_value(input)?;
    let bypass_read = parsed.fresh;
    parsed.fresh = false;
    let key = super::web_search::cache_key(&parsed);
    parsed.fresh = bypass_read;
    run_cached_web_effect(
        root,
        work,
        actor,
        "web.search",
        key,
        bypass_read,
        || async move {
            let ws = working_directory_async(root).await;
            let (receipt, output) = super::web_search::search(parsed, ws.as_deref(), || {
                control_stopped_async(root, work, actor)
            })
            .await?;
            Ok((receipt, output.map(ReturnedFile::WebSearch)))
        },
    )
    .await
}

async fn browse_web(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let mut parsed: super::web_browse::Browse = serde_json::from_value(input)?;
    let bypass_read = parsed.fresh;
    parsed.fresh = false;
    let key = super::web_browse::cache_key(&parsed);
    parsed.fresh = bypass_read;
    let query = parsed.query.clone();
    let link_filter = parsed.link_filter.clone();
    let (mut receipt, file) = run_cached_web_effect(
        root,
        work,
        actor,
        "web.browse",
        key,
        bypass_read,
        || async move {
            let ws = working_directory_async(root).await;
            let (receipt, output) =
                super::web_browse::browse_async(parsed, ws.as_deref(), || {
                    control_stopped_async(root, work, actor)
                })
                .await?;
            Ok((receipt, output.map(ReturnedFile::WebBrowse)))
        },
    )
    .await?;
    if receipt["cached"] == true {
        let base_receipt = receipt.clone();
        let reproject_res: Result<Value> = async {
            let mut store = AsyncStore::open(root).await?;
            store
                .retry_busy(move |s| {
                    let mut projected = base_receipt.clone();
                    super::web_browse::reproject_cached_receipt(
                        &s.db,
                        &mut projected,
                        query.as_deref(),
                        link_filter.as_deref(),
                    )?;
                    Ok(projected)
                })
                .await
        }
        .await;
        match reproject_res {
            Ok(projected) => receipt = projected,
            Err(err) => {
                emit_runner_jsonl(json!({
                    "event": "web_browse_reproject_error",
                    "work": work,
                    "actor": actor,
                    "error": sanitize_user_facing_error(&err.to_string()),
                }));
            }
        }
    }
    Ok((receipt, file))
}

const MAX_CONCURRENT_READ_WEB_EFFECTS: usize = 4;

fn is_parallel_safe_outbox_tool(tool: &str) -> bool {
    matches!(
        tool,
        "web.search"
            | "web.fetch"
            | "web.browse"
            | "workspace.list"
            | "workspace.find"
            | "image.read"
            | "image.render_svg"
            | "document.print_html"
            | "document.render_pdf"
            | "compute.inspect"
            | "geometry.inspect_stl"
            | "geometry.render"
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkspaceLockMode {
    None,
    Read,
    Write,
}

fn workspace_lock_mode(op: &Operation) -> WorkspaceLockMode {
    match op.tool.as_str() {
        "command.local" => {
            match serde_json::from_value::<super::commands::local::Run>(op.input.clone()) {
                Ok(run)
                    if run.receiving.is_some()
                        || run.effective_directory()
                            == super::commands::local::Directory::Scratch =>
                {
                    WorkspaceLockMode::None
                }
                _ => WorkspaceLockMode::Write,
            }
        }
        "command.run" | "command.install" | "geometry.install" | "workspace.bundle" => {
            WorkspaceLockMode::Write
        }
        "workspace.write"
        | "workspace.edit"
        | "workspace.list"
        | "workspace.find"
        | "workspace.open"
        | "asset.import"
        | "image.read" => WorkspaceLockMode::Read,
        _ => WorkspaceLockMode::None,
    }
}

#[allow(dead_code)]
enum WorkspaceLockGuard {
    Read(tokio::sync::OwnedRwLockReadGuard<()>),
    Write(tokio::sync::OwnedRwLockWriteGuard<()>),
}

static WORKSPACE_MUTATION_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::RwLock<()>>>>,
> = std::sync::OnceLock::new();

fn workspace_mutation_lock(root: &Path) -> Arc<tokio::sync::RwLock<()>> {
    let map = WORKSPACE_MUTATION_LOCKS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(root) {
            return Arc::clone(existing);
        }
    }
    let key = canonical_state_root(root);
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Arc::clone(existing);
    }
    if guard.len() > 64 {
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    let lock = Arc::new(tokio::sync::RwLock::new(()));
    guard.insert(key, Arc::clone(&lock));
    lock
}

fn collect_object_digest(val: Option<&Value>, out: &mut BTreeSet<String>) {
    if let Some(s) = val.and_then(Value::as_str) {
        if let Some(digest) = s.strip_prefix("object:") {
            if !digest.is_empty() {
                out.insert(digest.to_owned());
            }
        }
    }
}

fn record_tool_result_provenance(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    tool: &str,
    receipt_digest: &str,
    value: &Value,
    source_event_seq: i64,
) -> Result<()> {
    let visibility = if tool == "persona.assess" {
        "private"
    } else {
        "work"
    };
    store::record_object_provenance(
        db,
        receipt_digest,
        work,
        actor,
        "tool_result",
        Some(tool),
        visibility,
        source_event_seq,
    )?;
    let mut inner = BTreeSet::new();
    for key in [
        "reference",
        "links_reference",
        "screenshot_reference",
        "manifest",
        "object",
        "retained_blob",
        "mesh",
        "diagnostics",
        "dependencies",
        "receipt",
    ] {
        collect_object_digest(value.get(key), &mut inner);
    }
    collect_object_digest(value.pointer("/stdout/object"), &mut inner);
    collect_object_digest(value.pointer("/stderr/object"), &mut inner);
    collect_object_digest(value.pointer("/result/stdout/object"), &mut inner);
    collect_object_digest(value.pointer("/result/stderr/object"), &mut inner);
    collect_object_digest(value.pointer("/result/stdin_text/object"), &mut inner);
    if let Some(outputs) = value.pointer("/result/outputs").and_then(Value::as_object) {
        for item in outputs.values() {
            collect_object_digest(item.get("object"), &mut inner);
        }
    }
    if let Some(files) = value.get("files").and_then(Value::as_array) {
        for item in files {
            collect_object_digest(item.get("object"), &mut inner);
            collect_object_digest(item.get("reference"), &mut inner);
        }
    }
    for digest in inner {
        if digest != receipt_digest {
            store::record_object_provenance(
                db,
                &digest,
                work,
                actor,
                "tool_output",
                Some(tool),
                visibility,
                source_event_seq,
            )?;
        }
    }
    Ok(())
}

async fn execute_outbox_effect(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: &str,
    op: Operation,
) -> Result<(Value, Option<ReturnedFile>)> {
    match op.tool.as_str() {
        "document.print_html" | "document.render_pdf" => pdf::execute(root, work, actor, op).await,
        "web.fetch" => fetch_source(root, work, actor, op.input).await,
        "web.search" => search_web(root, work, actor, op.input).await,
        "web.browse" => browse_web(root, work, actor, op.input).await,
        "workspace.bundle" => bundle_project(root, work, actor, invocation, op.input).await,
        _ => external(root, work, actor, invocation, &op)
            .await
            .map(|value| (value, None)),
    }
}

fn canceled_control_since(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    snapshot_control_versions: &Value,
) -> Result<Option<(String, String, String)>> {
    let Some(base_versions) = snapshot_control_versions.as_object() else {
        return Ok(None);
    };
    let mut stmt = db.prepare_cached(
        "SELECT v.revision, json_extract(CAST(o.bytes AS TEXT), '$.reason')
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind = 'control'
           AND v.id = ?1
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT), '$.state') = 'canceled'
           AND CAST(json_extract(CAST(o.bytes AS TEXT), '$.revision') AS INTEGER) > ?2
         ORDER BY v.revision DESC
         LIMIT 1",
    )?;
    for scope in [
        "global".to_owned(),
        format!("work:{work}"),
        format!("persona:{actor}"),
    ] {
        let base_rev = base_versions.get(&scope).and_then(Value::as_i64).unwrap_or(0);
        let row: Option<(i64, Option<String>)> = stmt
            .query_row(params![&scope, base_rev], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((ver_rev, reason)) = row {
            let control_ref = format!("control:{scope}@{ver_rev}");
            let cancel_reason = reason
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Canceled by execution control before dispatch.".to_owned());
            return Ok(Some((scope, control_ref, cancel_reason)));
        }
    }
    Ok(None)
}

async fn effects_with_store(
    store: &mut AsyncStore,
    actor: &str,
    selected_work: &str,
) -> Result<()> {
    let root = store.root.clone();
    loop {
        let batch_plan = {
            let actor_owned = actor.to_owned();
            let selected_work_owned = selected_work.to_owned();
            store
                .retry_busy(
                    move |s| -> Result<Option<(Vec<(String, String, String, Operation)>, WorkspaceLockMode)>> {
                        let pending_rows: Vec<(String, String, String, String)> = {
                            let mut stmt = s.db.prepare_cached(
                                "SELECT id,work,invocation,operation FROM outbox
                                 WHERE actor=?1 AND work=?2 AND state='pending'
                                 ORDER BY rowid
                                 LIMIT ?3",
                            )?;
                            let rows = stmt
                                .query_map(
                                    params![
                                        &actor_owned,
                                        &selected_work_owned,
                                        MAX_CONCURRENT_READ_WEB_EFFECTS as i64
                                    ],
                                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                                )?
                                .collect::<std::result::Result<Vec<_>, _>>()?;
                            rows
                        };
                        if pending_rows.is_empty() {
                            return Ok(None);
                        }
                        // Batch up to MAX_CONCURRENT_READ_WEB_EFFECTS contiguous parallel-safe
                        // outbox effects that share the exact same `WorkspaceLockMode`, while
                        // keeping mutating tools (`workspace.write`, `command.local`, etc.)
                        // strictly ordered. Never batch `WorkspaceLockMode::Read` workspace ops
                        // with slow lock-free ops (`web.browse`, `web.search`, `web.fetch`, etc.)
                        // so `WORKSPACE_MUTATION_LOCKS.read()` is never held across network/browser I/O.
                        let mut candidate_batch: Vec<(String, String, String, Operation)> =
                            Vec::with_capacity(pending_rows.len());
                        let mut batch_lock_mode = WorkspaceLockMode::None;
                        for (effect, work, invocation, operation_digest) in pending_rows {
                            let op: Operation = store::object(&s.db, &operation_digest)?;
                            let op_lock_mode = workspace_lock_mode(&op);
                            if candidate_batch.is_empty() {
                                let parallel_safe = is_parallel_safe_outbox_tool(&op.tool);
                                batch_lock_mode = op_lock_mode;
                                candidate_batch.push((effect, work, invocation, op));
                                if !parallel_safe {
                                    break;
                                }
                            } else if is_parallel_safe_outbox_tool(&op.tool)
                                && op_lock_mode == batch_lock_mode
                            {
                                candidate_batch.push((effect, work, invocation, op));
                            } else {
                                break;
                            }
                        }
                        let first_work = &candidate_batch[0].1;
                        if control_observation(s, first_work, &actor_owned).is_some() {
                            return Ok(None);
                        }
                        Ok(Some((candidate_batch, batch_lock_mode)))
                    },
                )
                .await?
        };
        let Some((candidate_batch, batch_lock_mode)) = batch_plan else {
            return Ok(());
        };
        let first_work = candidate_batch[0].1.clone();
        // Operation-aware workspace RwLock BEFORE transitioning outbox state to
        // `'dispatched'` so stop signals leave rows cleanly `'pending'`.
        // `batch_lock_mode` is uniform across `candidate_batch`.
        let _ws_mutation_guard = match batch_lock_mode {
            WorkspaceLockMode::None => None,
            WorkspaceLockMode::Read => {
                let lock = workspace_mutation_lock(&root);
                let acquire = lock.read_owned();
                tokio::pin!(acquire);
                let guard = loop {
                    tokio::select! {
                        g = &mut acquire => break g,
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if control_stopped_async(&root, &first_work, actor).await {
                                return Ok(());
                            }
                        }
                    }
                };
                Some(WorkspaceLockGuard::Read(guard))
            }
            WorkspaceLockMode::Write => {
                let lock = workspace_mutation_lock(&root);
                let acquire = lock.write_owned();
                tokio::pin!(acquire);
                let guard = loop {
                    tokio::select! {
                        g = &mut acquire => break g,
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if control_stopped_async(&root, &first_work, actor).await {
                                return Ok(());
                            }
                        }
                    }
                };
                Some(WorkspaceLockGuard::Write(guard))
            }
        };
        let (dispatched_batch, any_superseded) = {
            let actor_owned = actor.to_owned();
            store
                .retry_busy_tx(move |db| {
                    let mut dispatched = Vec::with_capacity(candidate_batch.len());
                    let mut superseded = false;
                    for (effect, work, invocation, op) in &candidate_batch {
                        if store::stopped(db, work, &actor_owned)?.is_some()
                            || crate::process_control::signal().is_some()
                        {
                            break;
                        }
                        let source = source_snapshot(db, invocation)?;
                        if let Some((scope, control_ref, cancel_reason)) = canceled_control_since(
                            db,
                            work,
                            &actor_owned,
                            &source.data["control_versions"],
                        )? {
                            let result = store::put(
                                db,
                                &json!({
                                    "dispatched": false,
                                    "success": false,
                                    "canceled": true,
                                    "automatic_retry": false,
                                    "control": control_ref,
                                    "scope": scope,
                                    "reason": cancel_reason,
                                }),
                            )?;
                            let changed = db.execute(
                                "UPDATE outbox SET state='superseded',result=?2 WHERE id=?1 AND state='pending'",
                                params![effect, result],
                            )?;
                            if changed == 1 {
                                store::clear_outbox_claims_for(db, effect)?;
                                store::event(
                                    db,
                                    work,
                                    &actor_owned,
                                    &actor_owned,
                                    "tool_result",
                                    &json!({
                                        "operation": op.id,
                                        "tool": op.tool,
                                        "effect": effect,
                                        "result": format!("object:{result}"),
                                        "context": "complete",
                                        "canceled_by_control": control_ref,
                                    }),
                                    Some(invocation),
                                )?;
                            }
                            superseded = true;
                            continue;
                        }
                        let current = store::required(db, "persona", &actor_owned)?;
                        let mandate = store::required(db, "work", work)?;
                        let persona_changed = current.reference.revision != source.persona_revision
                            && !(op.tool != "persona.assess"
                                && source.persona_revision.checked_add(1)
                                    == Some(current.reference.revision)
                                && store::written_by(db, &current, invocation)?);
                        let work_changed = snapshot_work_reference(&source.data)
                            != Some(mandate.reference.handle().as_str());
                        if persona_changed || work_changed {
                            let result = store::put(
                                db,
                                &json!({
                                    "dispatched": false,
                                    "success": false,
                                    "reason": "The mandate or the persona configuration changed before dispatch. Reconsider the effect in a fresh decision.",
                                    "current_persona": current.reference.handle(),
                                    "current_work": mandate.reference.handle(),
                                }),
                            )?;
                            let changed = db.execute(
                                "UPDATE outbox SET state='superseded',result=?2 WHERE id=?1 AND state='pending'",
                                params![effect, result],
                            )?;
                            if changed > 0 {
                                store::clear_outbox_claims_for(db, effect)?;
                                store::event(
                                    db,
                                    work,
                                    &actor_owned,
                                    &actor_owned,
                                    "tool_result",
                                    &json!({
                                        "operation": op.id,
                                        "tool": op.tool,
                                        "effect": effect,
                                        "result": format!("object:{result}"),
                                        "context": "complete",
                                    }),
                                    Some(invocation),
                                )?;
                                superseded = true;
                            }
                            continue;
                        }
                        let changed = db.execute(
                            "UPDATE outbox SET state='dispatched' WHERE id=?1 AND state='pending'",
                            [effect.as_str()],
                        )?;
                        if changed != 1 {
                            return Err(failure("effect dispatch lost ownership"));
                        }
                        dispatched.push((
                            effect.clone(),
                            work.clone(),
                            invocation.clone(),
                            op.clone(),
                        ));
                    }
                    Ok((dispatched, superseded))
                })
                .await?
        };
        if any_superseded {
            notify_workspace_wakeup(&root);
        }
        if dispatched_batch.is_empty() {
            let fw = first_work;
            let act = actor.to_owned();
            if store
                .run(move |s| Ok(control_observation(s, &fw, &act).is_some()))
                .await?
            {
                return Ok(());
            }
            continue;
        }
        let completed_batch: Vec<(String, String, String, Operation, Value, Option<ReturnedFile>)> =
            if dispatched_batch.len() == 1 {
                let (effect, work, invocation, op) = dispatched_batch.into_iter().next().unwrap();
                let result =
                    execute_outbox_effect(&root, &work, actor, &invocation, op.clone()).await;
                let (value, file) = match result {
                    Ok(pair) => pair,
                    Err(error) => (
                        json!({"error":sanitize_user_facing_error(&error.to_string()),"success":false,"automatic_retry":false}),
                        None,
                    ),
                };
                vec![(effect, work, invocation, op, value, file)]
            } else {
                let mut effect_tasks = tokio::task::JoinSet::new();
                let mut task_indices: std::collections::HashMap<tokio::task::Id, usize> =
                    std::collections::HashMap::with_capacity(dispatched_batch.len());
                for (idx, (_, work, invocation, op)) in dispatched_batch.iter().enumerate() {
                    let root_owned = root.clone();
                    let work_owned = work.clone();
                    let actor_owned = actor.to_owned();
                    let invocation_owned = invocation.clone();
                    let op_owned = op.clone();
                    let handle = effect_tasks.spawn(async move {
                        execute_outbox_effect(
                            &root_owned,
                            &work_owned,
                            &actor_owned,
                            &invocation_owned,
                            op_owned,
                        )
                        .await
                    });
                    task_indices.insert(handle.id(), idx);
                }
                let mut outcomes: Vec<Option<Result<(Value, Option<ReturnedFile>)>>> =
                    (0..dispatched_batch.len()).map(|_| None).collect();
                while let Some(joined) = effect_tasks.join_next_with_id().await {
                    match joined {
                        Ok((id, res)) => {
                            if let Some(idx) = task_indices.remove(&id) {
                                outcomes[idx] = Some(res);
                            }
                        }
                        Err(join_err) => {
                            if let Some(idx) = task_indices.remove(&join_err.id()) {
                                outcomes[idx] = Some(Err(failure(format!(
                                    "outbox effect task panicked or aborted: {join_err}"
                                ))));
                            }
                        }
                    }
                }
                dispatched_batch
                    .into_iter()
                    .zip(outcomes.into_iter())
                    .map(|((effect, work, invocation, op), res_opt)| {
                        let (value, file) = match res_opt.unwrap_or_else(|| {
                            Err(failure("outbox effect produced no outcome"))
                        }) {
                            Ok(pair) => pair,
                            Err(error) => (
                                json!({"error":sanitize_user_facing_error(&error.to_string()),"success":false,"automatic_retry":false}),
                                None,
                            ),
                        };
                        (effect, work, invocation, op, value, file)
                    })
                    .collect()
            };
        // Pre-hash ReturnedFile payloads completely outside SQLite's BEGIN IMMEDIATE lock.
        let has_any_file = completed_batch.iter().any(|(_, _, _, _, _, f)| f.is_some());
        let prepared_batch: Vec<(
            String,
            String,
            String,
            Operation,
            Value,
            Option<PreparedReturnedFile>,
            Option<String>,
        )> = if has_any_file {
            tokio::task::spawn_blocking(move || {
                completed_batch
                    .into_iter()
                    .map(|(effect, work, invocation, op, value, file)| match file {
                        Some(returned) => match returned.prepare() {
                            Ok(prepared) => {
                                (effect, work, invocation, op, value, Some(prepared), None)
                            }
                            Err(err) => (
                                effect,
                                work,
                                invocation,
                                op,
                                value,
                                None,
                                Some(err.to_string()),
                            ),
                        },
                        None => (effect, work, invocation, op, value, None, None),
                    })
                    .collect()
            })
            .await
            .map_err(|e| failure(format!("blocking returned file hash task panicked: {e}")))?
        } else {
            completed_batch
                .into_iter()
                .map(|(effect, work, invocation, op, value, _)| {
                    (effect, work, invocation, op, value, None, None)
                })
                .collect()
        };
        let completed_logs = {
            let actor_owned = actor.to_owned();
            store
                .retry_busy_tx(move |db| {
                    let mut logs = Vec::with_capacity(prepared_batch.len());
                    for (effect, work, invocation, op, base_value, file, prep_err) in
                        &prepared_batch
                    {
                        let mut value = base_value.clone();
                        if let Some(prep_err_msg) = prep_err.as_deref() {
                            let prior = std::mem::take(&mut value);
                            value = json!({
                                "error": sanitize_user_facing_error_for_db(
                                    db,
                                    &format!("Host output retention failed after execution: {prep_err_msg}"),
                                ),
                                "success": false,
                                "automatic_retry": false,
                                "execution_observed": prior,
                            });
                        } else if let Some(file) = file.as_ref() {
                            if let Err(retain_err) = file.retain(db, &mut value) {
                                if is_transient_sqlite_busy(&retain_err) {
                                    return Err(retain_err);
                                }
                                let prior = std::mem::take(&mut value);
                                value = json!({
                                    "error": sanitize_user_facing_error_for_db(
                                        db,
                                        &format!("Host output retention failed after execution: {retain_err}"),
                                    ),
                                    "success": false,
                                    "automatic_retry": false,
                                    "execution_observed": prior,
                                });
                            }
                        }
                        let digest = store::put(db, &value)?;
                        if db.execute(
                            "UPDATE outbox SET state='completed',result=?2 WHERE id=?1 AND state='dispatched'",
                            params![effect, digest],
                        )? != 1
                        {
                            return Err(failure("Effect completion lost its dispatched outbox entry"));
                        }
                        if matches!(op.tool.as_str(), "workspace.write" | "workspace.edit") {
                            let norm_path = op.input["path"]
                                .as_str()
                                .and_then(|p| super::workspace::normalize_relative_path(p).ok());
                            let final_head = value["error"]
                                .is_null()
                                .then(|| {
                                    value["sha256"].as_str().zip(
                                        value["bytes"]
                                            .as_u64()
                                            .and_then(|b| usize::try_from(b).ok()),
                                    )
                                })
                                .flatten();
                            if let Some(path) = norm_path {
                                store::clear_workspace_file_outbox(
                                    db,
                                    &path,
                                    effect,
                                    final_head,
                                    now(),
                                )?;
                            } else {
                                store::clear_outbox_claims_for(db, effect)?;
                            }
                        }
                        let event_seq = store::event(
                            db,
                            work,
                            &actor_owned,
                            &actor_owned,
                            "tool_result",
                            &json!({"operation":op.id,"tool":op.tool,"effect":effect,"result":format!("object:{digest}"),"context":"complete"}),
                            Some(invocation),
                        )?;
                        record_tool_result_provenance(
                            db,
                            work,
                            &actor_owned,
                            &op.tool,
                            &digest,
                            &value,
                            event_seq,
                        )?;
                        if op.tool == "command.local" {
                            if let Err(check_err) = super::commands::local::publish_receiving_check(
                                db,
                                &actor_owned,
                                invocation,
                                effect,
                                &value,
                                &digest,
                            ) {
                                if is_transient_sqlite_busy(&check_err) {
                                    return Err(check_err);
                                }
                                emit_runner_jsonl(json!({
                                    "event": "receiving_check_publish_error",
                                    "work": work,
                                    "actor": &actor_owned,
                                    "effect": effect,
                                    "error": sanitize_user_facing_error_for_db(db, &check_err.to_string()),
                                }));
                            }
                        }
                        logs.push((op.tool.clone(), effect.clone(), digest));
                    }
                    Ok(logs)
                })
                .await?
        };
        notify_workspace_wakeup(&root);
        for (tool, effect, result_digest) in completed_logs {
            emit_runner_jsonl(json!({"event":"effect_completed","actor":actor,"tool":tool,"effect":effect,"result_digest":result_digest}));
        }
    }
}

const GEOMETRY_INSTALL_PACKAGE: &str = "openscad-wasm-0.0.4";
const GEOMETRY_INSTALL_MODULE_SHA256: &str =
    "129a861c3acc1070ea88d8806fa3c1f286fc5a6cb96d9252fd6e4f27a88079ab";

struct ReconciledOutbox {
    value: Value,
    workspace_head: Option<(String, String, Option<(String, usize)>)>,
}

fn resolve_outbox_workspace_dir(db: &rusqlite::Connection, call: &str) -> Option<PathBuf> {
    source_snapshot(db, call)
        .ok()
        .and_then(|s| s.data["host_working_directory"].as_str().map(PathBuf::from))
        .or_else(|| {
            store::required(db, "config", "runtime")
                .ok()
                .and_then(|c| serde_json::from_value::<Config>(c.body).ok())
                .map(|cfg| cfg.working_directory)
        })
}

fn reconcile_outbox_destination(
    db: &rusqlite::Connection,
    effect: &str,
    work: &str,
    actor: &str,
    call: &str,
    op: &Operation,
) -> Result<Option<ReconciledOutbox>> {
    match op.tool.as_str() {
        "command.local" | "command.run" => {
            let prefix = if op.tool == "command.local" {
                "local-"
            } else {
                "command-"
            };
            let origin = super::commands::Origin {
                actor,
                work: Some(work),
                invocation: Some(call),
                operation: Some(&op.id),
            };
            let Ok(bytes) = serde_json::to_vec(&origin) else {
                return Ok(None);
            };
            let run_id = format!("{prefix}{}", crate::store::sha256_bytes(&bytes));
            if let Some(record) = store::head(db, "command_run", &run_id)? {
                return Ok(Some(ReconciledOutbox {
                    value: json!({"receipt": record.reference.handle(), "result": record.body}),
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "command.install" => {
            let Ok(input) = serde_json::from_value::<super::commands::Install>(op.input.clone())
            else {
                return Ok(None);
            };
            let Ok(digest) = super::commands::validate_install(db, &input) else {
                return Ok(None);
            };
            let install_id = match input.engine {
                super::commands::Engine::Ngspice => "ngspice-wasm-0.0.0".to_owned(),
                super::commands::Engine::Python => "cpython-wasi-3.12.0".to_owned(),
                super::commands::Engine::Wasi => format!("wasi-{digest}"),
            };
            let Some(record) = store::head(db, "installation", &install_id)? else {
                return Ok(None);
            };
            let expected_program = format!("object:{digest}");
            if record.body["format"] == "portable-command-v1"
                && record.body["engine"] == json!(input.engine)
                && record.body["program"] == expected_program
                && store::bytes(db, &digest).is_ok()
            {
                let already_installed = !store::written_by(db, &record, call)?;
                return Ok(Some(ReconciledOutbox {
                    value: json!({
                        "installation": record.reference.handle(),
                        "record": record.body,
                        "already_installed": already_installed,
                    }),
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "geometry.install" => {
            let Some(record) = store::head(db, "installation", GEOMETRY_INSTALL_PACKAGE)? else {
                return Ok(None);
            };
            let expected_module = format!("object:{GEOMETRY_INSTALL_MODULE_SHA256}");
            if record.body["package"] == "openscad-wasm"
                && record.body["module"] == expected_module
                && store::bytes(db, GEOMETRY_INSTALL_MODULE_SHA256).is_ok()
            {
                let already_installed = !store::written_by(db, &record, call)?;
                return Ok(Some(ReconciledOutbox {
                    value: json!({
                        "installation": record.reference.handle(),
                        "already_installed": already_installed,
                        "record": record.body,
                    }),
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "persona.assess" => {
            let found: Option<(String, i64)> = db
                .query_row(
                    "SELECT v.id, v.revision
                     FROM versions v
                     JOIN objects o ON o.digest = v.digest
                     WHERE v.kind = 'assessment'
                       AND v.invocation = ?1
                       AND json_valid(CAST(o.bytes AS TEXT))
                       AND json_extract(CAST(o.bytes AS TEXT), '$.owner') = ?2
                       AND json_extract(CAST(o.bytes AS TEXT), '$.source_operation') = ?3
                     ORDER BY v.revision DESC
                     LIMIT 1",
                    params![call, actor, op.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, rev)) = found {
                let record = store::exact(db, &format!("assessment:{id}@{rev}"))?;
                let completed = record.body["completed"] == true;
                return Ok(Some(ReconciledOutbox {
                    value: json!({
                        "assessment": record.reference.handle(),
                        "success": completed,
                        "result": record.body,
                    }),
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "asset.import" => {
            let found: Option<(String, i64)> = db
                .query_row(
                    "SELECT v.id, v.revision
                     FROM versions v
                     JOIN objects o ON o.digest = v.digest
                     WHERE v.kind = 'asset'
                       AND v.invocation = ?1
                       AND json_valid(CAST(o.bytes AS TEXT))
                       AND json_extract(CAST(o.bytes AS TEXT), '$.origin_operation') = ?2
                     ORDER BY v.revision DESC
                     LIMIT 1",
                    params![call, op.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, rev)) = found {
                let record = store::exact(db, &format!("asset:{id}@{rev}"))?;
                let blob = record.body["blob"].as_str().unwrap_or_default().to_owned();
                let byte_len = store::bytes(db, &blob).map(|b| b.len()).unwrap_or(0);
                let mut result = json!({
                    "reference": record.reference.handle(),
                    "blob": blob,
                    "bytes": byte_len,
                    "reconciled_from_store": true,
                });
                if !blob.is_empty() {
                    if let Some(other) =
                        super::discovery::other_registrations(db, &blob, &record.reference.id)?
                    {
                        result["existing_content"] = other;
                    }
                }
                return Ok(Some(ReconciledOutbox {
                    value: result,
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "web.fetch" | "web.search" | "web.browse" => {
            let mut browse_projection: Option<(Option<String>, Option<String>)> = None;
            let cache_key = match op.tool.as_str() {
                "web.fetch" => serde_json::from_value::<super::web::Fetch>(op.input.clone())
                    .ok()
                    .and_then(|p| super::web::cache_key(&p)),
                "web.search" => {
                    serde_json::from_value::<super::web_search::Search>(op.input.clone())
                        .ok()
                        .and_then(|p| super::web_search::cache_key(&p))
                }
                "web.browse" => {
                    serde_json::from_value::<super::web_browse::Browse>(op.input.clone())
                        .ok()
                        .and_then(|p| {
                            browse_projection = Some((p.query.clone(), p.link_filter.clone()));
                            super::web_browse::cache_key(&p)
                        })
                }
                _ => None,
            };
            let Some(key) = cache_key else {
                return Ok(None);
            };
            let inv_created: i64 = db
                .query_row(
                    "SELECT created FROM invocations WHERE id=?1",
                    [call],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let Some(entry) = store::get_web_cache(db, work, &op.tool, &key, 0)? else {
                return Ok(None);
            };
            let Ok(mut cached) = store::object::<Value>(db, &entry.receipt_digest) else {
                return Ok(None);
            };
            if !should_cache_web_receipt(&op.tool, &cached) {
                return Ok(None);
            }
            let min_ttl = now().saturating_sub(WEB_CACHE_TTL_SECONDS);
            if entry.actor == actor && entry.stored_at >= inv_created {
                if let Some((query, link_filter)) = browse_projection.as_ref() {
                    if let Err(err) = super::web_browse::reproject_cached_receipt(
                        db,
                        &mut cached,
                        query.as_deref(),
                        link_filter.as_deref(),
                    ) {
                        if is_transient_sqlite_busy(&err) {
                            return Err(err);
                        }
                        emit_runner_jsonl(json!({
                            "event": "web_browse_reproject_error",
                            "work": work,
                            "actor": actor,
                            "error": sanitize_user_facing_error_for_db(db, &err.to_string()),
                        }));
                    }
                }
                return Ok(Some(ReconciledOutbox {
                    value: cached,
                    workspace_head: None,
                }));
            }
            if entry.stored_at >= min_ttl {
                if let Some(obj) = cached.as_object_mut() {
                    obj.insert("cached".into(), json!(true));
                    obj.insert("cached_from_actor".into(), json!(entry.actor));
                    obj.insert("original_observed_at".into(), json!(entry.stored_at));
                }
                if let Some((query, link_filter)) = browse_projection.as_ref() {
                    if let Err(err) = super::web_browse::reproject_cached_receipt(
                        db,
                        &mut cached,
                        query.as_deref(),
                        link_filter.as_deref(),
                    ) {
                        if is_transient_sqlite_busy(&err) {
                            return Err(err);
                        }
                        emit_runner_jsonl(json!({
                            "event": "web_browse_reproject_error",
                            "work": work,
                            "actor": actor,
                            "error": sanitize_user_facing_error_for_db(db, &err.to_string()),
                        }));
                    }
                }
                return Ok(Some(ReconciledOutbox {
                    value: cached,
                    workspace_head: None,
                }));
            }
            Ok(None)
        }
        "workspace.write" => {
            let Ok(input) = serde_json::from_value::<tools::WorkspaceWrite>(op.input.clone())
            else {
                return Ok(None);
            };
            let Some(directory) = resolve_outbox_workspace_dir(db, call) else {
                return Ok(None);
            };
            let Ok(norm_path) = super::workspace::normalize_relative_path(&input.path) else {
                return Ok(None);
            };
            let expected_pre_sha =
                super::workspace::normalize_expected_sha256(input.expected_sha256.as_deref());
            let expected_bytes = input.text.as_bytes();
            let expected_post_sha = crate::store::sha256_bytes(expected_bytes);
            match super::workspace::hash_file_streaming(&directory, &norm_path) {
                Ok((disk_sha, disk_len)) if disk_sha == expected_post_sha => {
                    store::put_bytes(db, "text/plain; charset=utf-8", expected_bytes)?;
                    let byte_len = usize::try_from(disk_len).unwrap_or(expected_bytes.len());
                    let value = json!({
                        "path": &norm_path,
                        "bytes": byte_len,
                        "sha256": disk_sha,
                        "object": format!("object:{disk_sha}"),
                        "created_or_updated": if expected_pre_sha.is_some() { "updated" } else { "created" },
                        "reconciled_from_disk": true,
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), Some((disk_sha, byte_len))));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                Ok((disk_sha, disk_len))
                    if expected_pre_sha == Some(disk_sha.as_str()) =>
                {
                    let value = json!({
                        "path": &norm_path,
                        "success": false,
                        "applied": false,
                        "automatic_retry": false,
                        "reconciled_from_disk": true,
                        "actual_sha256": disk_sha,
                        "actual_bytes": disk_len,
                        "error": "Interrupted before disk commit; destination file still matches pre-write SHA-256 (never replayed automatically)",
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), None));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                Err(err)
                    if expected_pre_sha.is_none()
                        && !input.overwrite
                        && err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    let value = json!({
                        "path": &norm_path,
                        "success": false,
                        "applied": false,
                        "automatic_retry": false,
                        "reconciled_from_disk": true,
                        "error": "Interrupted before disk commit; destination file does not exist on disk (never replayed automatically)",
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), None));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                _ => Ok(None),
            }
        }
        "workspace.edit" => {
            let Ok(input) = serde_json::from_value::<tools::WorkspaceEdit>(op.input.clone()) else {
                return Ok(None);
            };
            let Some(directory) = resolve_outbox_workspace_dir(db, call) else {
                return Ok(None);
            };
            let Ok(norm_path) = super::workspace::normalize_relative_path(&input.path) else {
                return Ok(None);
            };
            let pre_sha = super::workspace::normalize_expected_sha256(
                input.expected_sha256.as_deref(),
            )
            .map(str::to_owned)
            .or_else(|| {
                store::get_workspace_file(db, &norm_path)
                    .ok()
                    .flatten()
                    .filter(|h| {
                        h.outbox_id.as_deref() == Some(effect) && !h.sha256.is_empty()
                    })
                    .map(|h| h.sha256)
            });
            let Some(pre_sha) = pre_sha else {
                return Ok(None);
            };
            let Ok(pre_bytes) = store::bytes(db, &pre_sha) else {
                return Ok(None);
            };
            let Ok(pre_text) = std::str::from_utf8(&pre_bytes) else {
                return Ok(None);
            };
            let Ok(expected_updated) = super::workspace::apply_exact_edit(
                pre_text,
                &input.old_text,
                &input.new_text,
                input.replace_all,
            ) else {
                return Ok(None);
            };
            let expected_bytes = expected_updated.as_bytes();
            let expected_post_sha = crate::store::sha256_bytes(expected_bytes);
            match super::workspace::hash_file_streaming(&directory, &norm_path) {
                Ok((disk_sha, disk_len)) if disk_sha == expected_post_sha => {
                    store::put_bytes(db, "text/plain; charset=utf-8", expected_bytes)?;
                    let byte_len = usize::try_from(disk_len).unwrap_or(expected_bytes.len());
                    let replacements = if input.replace_all {
                        pre_text.matches(&input.old_text).count()
                    } else {
                        1
                    };
                    let value = json!({
                        "path": &norm_path,
                        "replacements": replacements,
                        "bytes": byte_len,
                        "sha256": disk_sha,
                        "previous_sha256": pre_sha,
                        "object": format!("object:{disk_sha}"),
                        "reconciled_from_disk": true,
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), Some((disk_sha, byte_len))));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                Ok((disk_sha, disk_len)) if disk_sha == pre_sha => {
                    let value = json!({
                        "path": &norm_path,
                        "success": false,
                        "applied": false,
                        "automatic_retry": false,
                        "reconciled_from_disk": true,
                        "actual_sha256": disk_sha,
                        "actual_bytes": disk_len,
                        "error": "Interrupted before disk commit; destination file still matches pre-edit SHA-256 (never replayed automatically)",
                    });
                    let ws_head = Some((norm_path, effect.to_owned(), None));
                    Ok(Some(ReconciledOutbox {
                        value,
                        workspace_head: ws_head,
                    }))
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// Reconcile any `state='dispatched'` outbox rows for the given filter:
/// before falling back to `'uncertain'`, inspect destination reality and retained
/// receipts (`command_run`, `installation`, `assessment`, `asset`, `web_cache`,
/// and disk SHA-256 for `workspace.write` / `workspace.edit`). Only when
/// destination state cannot be confirmed either way, transition `dispatched -> uncertain`
/// and emit `uncertain_effect` (never blindly replaying!).
fn reconcile_dispatched_outbox(
    db: &rusqlite::Connection,
    work_filter: Option<&str>,
    actor_filter: Option<&str>,
    pause_on_uncertain: bool,
) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT id,work,actor,invocation,operation FROM outbox
         WHERE state='dispatched'
           AND (?1 IS NULL OR work=?1)
           AND (?2 IS NULL OR actor=?2)",
    )?;
    let rows = statement
        .query_map(params![work_filter, actor_filter], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (effect, work, actor, call, op_digest) in rows {
        let op: Option<Operation> = store::object(db, &op_digest).ok();
        let reconciled = match op.as_ref() {
            Some(op) => reconcile_outbox_destination(db, &effect, &work, &actor, &call, op)?,
            None => None,
        };
        if let (Some(op), Some(reconciled)) = (op.as_ref(), reconciled) {
            let mut value = reconciled.value;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("lane_c_reconciled".into(), json!(true));
            }
            let digest = store::put(db, &value)?;
            if db.execute(
                "UPDATE outbox SET state='completed',result=?2 WHERE id=?1 AND state='dispatched'",
                params![effect, digest],
            )? == 1
            {
                if let Some((path, outbox_id, final_head)) = reconciled.workspace_head {
                    store::clear_workspace_file_outbox(
                        db,
                        &path,
                        &outbox_id,
                        final_head
                            .as_ref()
                            .map(|(sha, len)| (sha.as_str(), *len)),
                        now(),
                    )?;
                } else {
                    store::clear_outbox_claims_for(db, &effect)?;
                }
                let event_seq = store::event(
                    db,
                    &work,
                    &actor,
                    &actor,
                    "tool_result",
                    &json!({"operation":op.id,"tool":op.tool,"effect":effect,"result":format!("object:{digest}"),"context":"complete","lane_c_reconciled":true}),
                    Some(&call),
                )?;
                record_tool_result_provenance(
                    db,
                    &work,
                    &actor,
                    &op.tool,
                    &digest,
                    &value,
                    event_seq,
                )?;
                if op.tool == "command.local" {
                    if let Err(check_err) = super::commands::local::publish_receiving_check(
                        db,
                        &actor,
                        &call,
                        &effect,
                        &value,
                        &digest,
                    ) {
                        emit_runner_jsonl(json!({
                            "event": "receiving_check_publish_error",
                            "work": work,
                            "actor": actor,
                            "effect": effect,
                            "error": sanitize_user_facing_error_for_db(db, &check_err.to_string()),
                        }));
                    }
                }
                continue;
            }
        }
        db.execute(
            "UPDATE outbox SET state='uncertain' WHERE id=?1 AND state='dispatched'",
            [&effect],
        )?;
        store::clear_outbox_claims_for(db, &effect)?;
        let mut uncertain_body = json!({
            "effect": effect,
            "automatic_retry": false,
            "action": "Inspect the actual host state before deciding any new action",
        });
        if let Some(op) = op.as_ref() {
            uncertain_body["operation"] = json!(op.id);
            uncertain_body["tool"] = json!(op.tool);
        }
        store::event(
            db,
            &work,
            "runtime",
            &actor,
            "uncertain_effect",
            &uncertain_body,
            Some(&call),
        )?;
        if pause_on_uncertain {
            pause(
                db,
                &actor,
                "Interrupted host dispatch requires reconciliation; it is never replayed automatically",
                Some(&call),
            )?;
        }
    }
    Ok(())
}

pub(super) fn recover_orphans(store: &mut Store, _lock: &RunnerLock) -> Result<()> {
    recover(store, None, None)
}

fn recover(store: &mut Store,work:Option<&str>,actor:Option<&str>) -> Result<()> {
    let interrupted = store.transaction(|db|{
        let mut interrupted = Vec::new();
        let mut statement=db.prepare("SELECT id,work,actor,state FROM invocations WHERE state IN ('prepared','dispatched','probe_prepared','probe_dispatched') AND (?1 IS NULL OR work=?1) AND (?2 IS NULL OR actor=?2)")?;
        let rows=statement.query_map(params![work,actor],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
        for (call,work,actor,state) in rows {
            let uncertain=state.ends_with("dispatched");
            db.execute("UPDATE invocations SET state=?2,updated=?3 WHERE id=?1",params![call,if uncertain{"uncertain"}else{"abandoned_preparation"},now()])?;
            store::event(db,&work,"runtime",&actor,"recovered_invocation",&json!({"invocation":call,"prior_state":state,"remote_result_unknown":uncertain,"automatic_retry":false}),Some(&call))?;
            if uncertain{pause(db,&actor,"Interrupted provider dispatch requires explicit review/resume; remote effects or charges may remain",Some(&call))?;}
            interrupted.push(call);
        }
        reconcile_dispatched_outbox(db, work, actor, true)?;
        let _ = super::workcell::reconcile_delegated_tasks(db);
        Ok(interrupted)
    })?;
    for call in interrupted {
        super::live::remove(&store.root, &call);
    }
    // A complete response can be adopted after a crash only against its exact
    // retained authority. It is never silently replayed against a fresh snapshot.
    let mut statement = store
        .db
        .prepare("SELECT id,snapshot FROM invocations WHERE state='responded' AND (?1 IS NULL OR work=?1) AND (?2 IS NULL OR actor=?2)")?;
    let rows = statement
        .query_map(params![work,actor], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(statement);
    for (call, source) in rows {
        super::live::remove(&store.root, &call);
        if let Err(error) = retry_busy_store(store, |store| operations::adopt(store, &call)) {
            if is_transient_sqlite_busy(&error) {
                return Err(error);
            }
            if error
                .downcast_ref::<super::operations::ConcurrentOperatorEvent>()
                .is_some()
            {
                cancel_responded_invocation(store, &call)?;
                continue;
            }
            let snapshot: Snapshot = store::object(&store.db, &source)?;
            if crate::process_control::signal().is_some()
                || store::stopped(&store.db, &snapshot.work, &snapshot.actor)?.is_some()
                || snapshot_is_stale(&store.db, &snapshot)?
            {
                cancel_responded_invocation(store, &call)?;
                continue;
            }
            if let Some(outcome) = reject(store, &snapshot, &error.to_string())? {
                if outcome.pause_applied {
                    invalidate_workspace_control_cache(&store.root);
                }
                emit_rejection_jsonl(
                    &snapshot.work,
                    &snapshot.actor,
                    &snapshot.invocation,
                    &outcome,
                );
            }
        }
    }
    Ok(())
}

fn runtime_pause_blocked_by_existing_control(
    db: &rusqlite::Connection,
    scope: &str,
) -> Result<bool> {
    let Some(existing) = super::controls::current(db, scope)? else {
        return Ok(false);
    };
    let state = existing["state"].as_str();
    let origin_kind = existing["origin"]["kind"].as_str();
    // Human main-breaker cancel/pause always wins over a runtime pause: never
    // downgrade any "canceled" control or overwrite an operator (or unattributed
    // non-runtime) "paused" control with Origin::Runtime.
    Ok(matches!(state, Some("canceled"))
        || (matches!(state, Some("paused")) && origin_kind != Some("runtime")))
}

fn pause(db: &rusqlite::Connection, actor: &str, reason: &str, invocation: Option<&str>) -> Result<()> {
    let scope = format!("persona:{actor}");
    if runtime_pause_blocked_by_existing_control(db, &scope)? {
        return Ok(());
    }
    let reason = sanitize_user_facing_error_for_db(db, reason);
    super::controls::change(
        db,
        &scope,
        "paused",
        &reason,
        super::controls::Origin::Runtime,
        invocation,
    )?;
    Ok(())
}

pub async fn run(root: &Path, watch: bool) -> Result<Value> {
    run_selected(root,watch,None,None,None).await
}

pub async fn run_selected(root:&Path,watch:bool,work:Option<&str>,actor:Option<&str>,from_activity:Option<&str>)->Result<Value> {
    drive(root,watch,work,actor,from_activity,None).await
}

/// Keep receiving chosen wake events while a Studio window follows this activity.
/// Releasing the listener finishes work already admitted and releases the runner lock.
pub async fn follow_activity(root:&Path,work:&str,finish:&std::sync::atomic::AtomicBool)->Result<Value> {
    drive(root,true,None,None,Some(work),Some(finish)).await
}

/// Schedule every eligible participation, including activities opened after the listener starts.
pub async fn follow_workspace(root:&Path,finish:&std::sync::atomic::AtomicBool)->Result<Value> {
    drive(root,true,None,None,None,Some(finish)).await
}

fn data_version(db: &rusqlite::Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

static WORKSPACE_WAKEUPS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<tokio::sync::Notify>>>,
> = std::sync::OnceLock::new();

struct WorkspaceWakeupGuard {
    key: PathBuf,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for WorkspaceWakeupGuard {
    fn drop(&mut self) {
        if let Some(map) = WORKSPACE_WAKEUPS.get() {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get(&self.key) {
                if existing
                    .upgrade()
                    .is_none_or(|arc| Arc::ptr_eq(&arc, &self.notify))
                {
                    guard.remove(&self.key);
                }
            }
        }
    }
}

fn register_workspace_wakeup(
    canonical_root: PathBuf,
) -> (Arc<tokio::sync::Notify>, WorkspaceWakeupGuard) {
    let notify = Arc::new(tokio::sync::Notify::new());
    let map = WORKSPACE_WAKEUPS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, weak| weak.strong_count() > 0);
        guard.insert(canonical_root.clone(), Arc::downgrade(&notify));
    }
    let guard = WorkspaceWakeupGuard {
        key: canonical_root,
        notify: Arc::clone(&notify),
    };
    (notify, guard)
}

pub(crate) fn notify_workspace_wakeup(root: &Path) {
    let Some(map) = WORKSPACE_WAKEUPS.get() else {
        return;
    };
    let target = {
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return;
        }
        guard.get(root).and_then(std::sync::Weak::upgrade)
    };
    let target = target.or_else(|| {
        let canon = canonical_state_root(root);
        if canon == root {
            return None;
        }
        let guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&canon).and_then(std::sync::Weak::upgrade)
    });
    if let Some(notify) = target {
        notify.notify_one();
    }
}

struct BrowserWorkersShutdownGuard;

static ACTIVE_RUNNER_DRIVES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

impl BrowserWorkersShutdownGuard {
    fn enter() -> Self {
        ACTIVE_RUNNER_DRIVES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self
    }
}

impl Drop for BrowserWorkersShutdownGuard {
    fn drop(&mut self) {
        if ACTIVE_RUNNER_DRIVES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            super::web_browse::shutdown_browser_workers();
        }
    }
}

/// Maximum future `wake_at_unix` horizon that a non-watch (`!watch`) run will
/// wait out before exiting. Short timers (e.g. 15s-300s) execute cleanly;
/// long-horizon timers (e.g. 24h) exit cleanly with a `runner_deferred_timers` notice.
const NON_WATCH_MAX_TIMER_WAIT_SECS: i64 = 300;

fn min_timestamp(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, y) => x.or(y),
    }
}

struct EligibleWorkItem {
    actor: String,
    work: String,
    ready_for_decision: bool,
    has_pending_outbox: bool,
    urgency_tier: u8,
}

fn promote_dispatch_waiter(actor: &str, tier: u8) {
    if let Some(gate) = LOCAL_LLM_DISPATCH_GATE.get() {
        gate.semaphore.promote_actor(actor, tier);
    }
    if let Some(gate) = COLAB_CLI_DISPATCH_GATE.get() {
        gate.semaphore.promote_actor(actor, tier);
    }
}

struct DriveScanData {
    version: i64,
    next_finish_requested: bool,
    shutting_down: bool,
    draining: bool,
    scan_next_wake: Option<i64>,
    scan_retry_wake: Option<i64>,
    scan_short_timer_wake: Option<i64>,
    scan_deferred_timer_wake: Option<i64>,
    orphan_responded: Vec<(String, String, String, String, bool)>,
    eligible: Vec<EligibleWorkItem>,
    promotions: Vec<(String, u8)>,
    work_closures: std::collections::HashMap<String, Value>,
}

enum DriveScanOutcome {
    NewTreeChildren(Vec<String>),
    Ready(DriveScanData),
}

const KV_COHORT_WAVE_TURNS: u64 = 2;

async fn drive(
    root: &Path,
    watch: bool,
    work: Option<&str>,
    actor: Option<&str>,
    from_activity: Option<&str>,
    finish: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Value> {
    let mut store = AsyncStore::open(root).await?;
    let _lock = RunnerLock::acquire(&store.root)?;
    let _browser_workers_guard = BrowserWorkersShutdownGuard::enter();
    if from_activity.is_some() && (work.is_some() || actor.is_some()) {
        return Err(failure(
            "Choose an activity tree or an exact work/persona filter",
        ));
    }
    {
        let work_owned = work.map(str::to_owned);
        let from_owned = from_activity.map(str::to_owned);
        let actor_owned = actor.map(str::to_owned);
        store
            .run(move |s| -> Result<()> {
                if let Some(id) = work_owned.as_deref().or(from_owned.as_deref()) {
                    store::required(&s.db, "work", id)?;
                }
                if let Some(id) = actor_owned.as_deref() {
                    store::required(&s.db, "persona", id)?;
                }
                if let (Some(w), Some(a)) = (work_owned.as_deref(), actor_owned.as_deref()) {
                    store::required(&s.db, "participation", &format!("{w}/{a}"))?;
                }
                Ok(())
            })
            .await?;
    }
    let scope = super::live::RunScope::selected(work, actor, from_activity);
    // A failure to publish optional Studio observations cannot prevent work.
    let mut owner = super::live::SessionOwner::publish(&store.root, scope, watch)
        .map_err(|e| {
            emit_runner_jsonl(json!({
                "event": "runner_observation_publish_failed",
                "error": sanitize_user_facing_error(&e.to_string()),
            }));
            e
        })
        .ok();
    {
        let recover_work = work.or(from_activity).map(str::to_owned);
        let recover_actor = actor.map(str::to_owned);
        store
            .retry_busy_write(move |s| {
                recover(s, recover_work.as_deref(), recover_actor.as_deref())
            })
            .await?;
    }
    let mut tree = from_activity.map(super::activity_tree::Tree::new);
    let root = store.root.clone();
    let _ = super::mcp_gateway::ensure_workspace_mcp_gateway(&root);
    let (wakeup, _wakeup_guard) = register_workspace_wakeup(root.clone());
    let (finish_tx, finish_rx) = tokio::sync::watch::channel(false);
    let mut busy = std::collections::BTreeMap::new();
    let mut tasks = tokio::task::JoinSet::new();
    let mut task_owners: std::collections::HashMap<tokio::task::Id, (String, String, Value)> =
        std::collections::HashMap::new();
    let mut served: std::collections::HashMap<
        String,
        std::collections::HashMap<String, (u64, u64)>,
    > = std::collections::HashMap::new();
    let mut actor_tier1_streak: std::collections::HashMap<String, u8> =
        std::collections::HashMap::new();
    let mut scheduling_order = 0u64;
    let mut observed_signal = None;
    let mut finish_requested = false;
    let mut last_checkpoint = std::time::Instant::now();
    let mut last_data_version: Option<i64> = None;
    let mut last_scan_unix = now();
    let mut next_wake = None::<i64>;
    let mut pending_child_recoveries: Vec<String> = Vec::new();
    let mut pending_leftover_cleanups: std::collections::BTreeMap<(String, String), bool> =
        std::collections::BTreeMap::new();
    loop {
        let released_now =
            finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
        if released_now || crate::process_control::signal().is_some() {
            let _ = finish_tx.send(true);
        }
        if let Some(signal) = crate::process_control::signal() {
            if observed_signal != Some(signal) {
                let signal_str = signal.to_owned();
                store
                    .retry_busy_tx(move |db| {
                        if !runtime_pause_blocked_by_existing_control(db, "global")? {
                            super::controls::change(
                                db,
                                "global",
                                "paused",
                                &signal_str,
                                super::controls::Origin::Runtime,
                                None,
                            )?;
                        }
                        Ok(())
                    })
                    .await?;
                invalidate_workspace_control_cache(&root);
                observed_signal = Some(signal);
                last_data_version = None;
            }
        }
        if !pending_leftover_cleanups.is_empty() {
            let ready_keys: Vec<((String, String), bool)> = pending_leftover_cleanups
                .iter()
                .filter(|((_, actor), _)| !busy.contains_key(actor))
                .map(|(k, &pause)| (k.clone(), pause))
                .collect();
            for ((cleanup_work, cleanup_actor), pause_on_uncertain) in ready_keys {
                match cleanup_worker_leftovers_async(
                    &mut store,
                    &root,
                    &cleanup_work,
                    &cleanup_actor,
                    pause_on_uncertain,
                )
                .await
                {
                    Ok(cleaned_calls) => {
                        pending_leftover_cleanups
                            .remove(&(cleanup_work.clone(), cleanup_actor.clone()));
                        last_data_version = None;
                        if !cleaned_calls.is_empty() {
                            emit_runner_jsonl(json!({
                                "event": "stale_invocation_cleaned",
                                "work": cleanup_work,
                                "actor": cleanup_actor,
                                "invocations": cleaned_calls,
                            }));
                        }
                    }
                    Err(err) if is_transient_sqlite_busy(&err) => {
                        drop(err);
                        last_data_version = None;
                        tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        if !pending_child_recoveries.is_empty() {
            let mut busy_hit = false;
            while let Some(child) = pending_child_recoveries.first().cloned() {
                let child_owned = child.clone();
                match store
                    .retry_busy_write(move |s| recover(s, Some(&child_owned), None))
                    .await
                {
                    Ok(()) => {
                        pending_child_recoveries.remove(0);
                        last_data_version = None;
                    }
                    Err(err) if is_transient_sqlite_busy(&err) => {
                        drop(err);
                        last_data_version = None;
                        busy_hit = true;
                        tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
            if busy_hit {
                continue;
            }
        }
        let scan_now = now();
        let clock_jumped_back = scan_now < last_scan_unix;
        let skip_scan = if !tasks.is_empty()
            && pending_leftover_cleanups.is_empty()
            && pending_child_recoveries.is_empty()
            && !released_now
            && !finish_requested
            && !clock_jumped_back
            && last_data_version.is_some()
            && next_wake.is_none_or(|t| scan_now < t)
        {
            match store.run(|s| data_version(&s.db)).await {
                Ok(cur_dv) if Some(cur_dv) == last_data_version => {
                    last_scan_unix = scan_now;
                    true
                }
                Ok(_) => false,
                Err(err) if is_transient_sqlite_busy(&err) => {
                    drop(err);
                    last_data_version = None;
                    tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                    continue;
                }
                Err(err) => return Err(err),
            }
        } else {
            false
        };
        let scan_data = if skip_scan {
            None
        } else {
            last_scan_unix = scan_now;
            let root_owned = root.clone();
            let session_owned = owner.as_ref().map(|o| o.id.clone());
            let work_filter = work.map(str::to_owned);
            let actor_filter = actor.map(str::to_owned);
            let busy_actors: std::collections::HashSet<String> = busy.keys().cloned().collect();
            let mut tree_in = tree.take();
            let (tree_back, scan_outcome) = store
                .run(move |s| -> Result<_> {
                    let outcome = s.snapshot(|db| -> Result<DriveScanOutcome> {
                        let controls = snapshot_workspace_controls(db)?;
                        update_workspace_control_cache(&root_owned, controls.clone());
                        let version = data_version(db)?;
                        if let Some(tree) = &mut tree_in {
                            let added = tree.refresh(db)?;
                            if !added.is_empty() {
                                return Ok(DriveScanOutcome::NewTreeChildren(added));
                            }
                        }
                        let next_finish_requested = finish_requested
                            || session_owned
                                .as_deref()
                                .is_some_and(|sid| controls.finish_sessions.contains(sid));
                        let shutting_down = released_now
                            || next_finish_requested
                            || crate::process_control::signal().is_some();
                        let draining = controls.admission_paused;
                        let retired_personas: std::collections::HashSet<String> = {
                            let mut stmt = db.prepare_cached(
                                "SELECT h.id FROM heads h
                                 JOIN objects o ON o.digest = h.digest
                                 WHERE h.kind = 'persona'
                                   AND json_valid(CAST(o.bytes AS TEXT))
                                   AND json_extract(CAST(o.bytes AS TEXT), '$.lifecycle') = 'retired'",
                            )?;
                            let mut set = std::collections::HashSet::new();
                            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                                set.insert(row?);
                            }
                            set
                        };
                        let pending_outbox: std::collections::HashMap<
                            String,
                            std::collections::HashMap<String, i64>,
                        > = {
                            let mut stmt = db.prepare_cached(
                                "SELECT actor, work, COUNT(*) FROM outbox WHERE state = 'pending' GROUP BY actor, work",
                            )?;
                            let mut map: std::collections::HashMap<
                                String,
                                std::collections::HashMap<String, i64>,
                            > = std::collections::HashMap::new();
                            for row in stmt.query_map([], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, i64>(2)?,
                                ))
                            })? {
                                let (a, w, cnt) = row?;
                                map.entry(w).or_default().insert(a, cnt);
                            }
                            map
                        };
                        let mut orphan_responded: Vec<(String, String, String, String, bool)> =
                            Vec::new();
                        if !shutting_down {
                            let mut q = db.prepare_cached(
                                "SELECT id, work, actor, snapshot FROM invocations
                                 WHERE state = 'responded'
                                 ORDER BY created, rowid",
                            )?;
                            let rows: Vec<(String, String, String, String)> = q
                                .query_map([], |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, String>(2)?,
                                        r.get::<_, String>(3)?,
                                    ))
                                })?
                                .collect::<std::result::Result<Vec<_>, _>>()?;
                            for (call_id, inv_work, inv_actor, snapshot_digest) in rows {
                                if work_filter.as_deref().is_some_and(|w| w != inv_work)
                                    || tree_in.as_ref().is_some_and(|t| !t.contains(&inv_work))
                                    || actor_filter.as_deref().is_some_and(|a| a != inv_actor)
                                    || retired_personas.contains(&inv_actor)
                                    || busy_actors.contains(&inv_actor)
                                    || controls.is_stopped(&inv_work, &inv_actor)
                                {
                                    continue;
                                }
                                let has_pending = pending_outbox
                                    .get(&inv_work)
                                    .and_then(|by_actor| by_actor.get(&inv_actor))
                                    .copied()
                                    .unwrap_or(0)
                                    > 0;
                                orphan_responded.push((
                                    call_id,
                                    inv_work,
                                    inv_actor,
                                    snapshot_digest,
                                    has_pending,
                                ));
                            }
                        }
                        // A narrow run leaves other activities' interrupted dispatches and
                        // retained responses intact. Those actors still have outstanding authority.
                        let occupied: std::collections::HashSet<String> = {
                            let mut q = db.prepare_cached(
                                "SELECT actor FROM invocations WHERE state IN ('prepared','dispatched','responded','probe_prepared','probe_dispatched') UNION SELECT actor FROM outbox WHERE state='dispatched'",
                            )?;
                            let mut actors = std::collections::HashSet::new();
                            for row in q.query_map([], |r| r.get::<_, String>(0))? {
                                actors.insert(row?);
                            }
                            actors
                        };
                        let max_seq_by_work: std::collections::HashMap<String, i64> = {
                            let mut map = std::collections::HashMap::new();
                            if let Some(w) = work_filter.as_deref() {
                                let mut stmt = db.prepare_cached(
                                    "SELECT COALESCE(MAX(seq), 0) FROM events WHERE work = ?1",
                                )?;
                                let max_seq: i64 = stmt.query_row([w], |r| r.get(0))?;
                                map.insert(w.to_owned(), max_seq);
                            } else {
                                let mut stmt = db.prepare_cached(
                                    "SELECT work, MAX(seq) FROM events GROUP BY work",
                                )?;
                                for row in stmt.query_map([], |r| {
                                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                                })? {
                                    let (w, seq) = row?;
                                    map.insert(w, seq);
                                }
                            }
                            map
                        };
                        let part_records =
                            match (work_filter.as_deref(), actor_filter.as_deref()) {
                                (Some(w), Some(a)) => {
                                    store::head(db, "participation", &format!("{w}/{a}"))?
                                        .into_iter()
                                        .collect::<Vec<_>>()
                                }
                                (Some(w), None) => store::in_work(db, "participation", w)?,
                                (None, _) => store::list(db, "participation")?,
                            };
                        let all_parts: Vec<Participation> = part_records
                            .into_iter()
                            .map(|record| -> Result<Participation> {
                                Ok(serde_json::from_value(record.body)?)
                            })
                            .collect::<Result<Vec<_>>>()?;
                        let mut raw_eligible: Vec<(String, String, bool, bool, i64, bool)> =
                            Vec::new();
                        let mut busy_waiting_parts: Vec<(String, String, i64)> = Vec::new();
                        let mut min_cursor: Option<i64> = None;
                        let mut scan_next_wake = None::<i64>;
                        let mut scan_retry_wake = None::<i64>;
                        let mut scan_short_timer_wake = None::<i64>;
                        let mut scan_deferred_timer_wake = None::<i64>;
                        for part in all_parts {
                            if part.declined
                                || part.departure.is_some()
                                || part.closed_by_activity.is_some()
                                || retired_personas.contains(&part.persona)
                                || work_filter.as_deref().is_some_and(|w| w != part.work)
                                || tree_in.as_ref().is_some_and(|t| !t.contains(&part.work))
                                || actor_filter.as_deref().is_some_and(|a| a != part.persona)
                                || occupied.contains(&part.persona)
                                || controls.is_stopped(&part.work, &part.persona)
                            {
                                continue;
                            }
                            if busy_actors.contains(&part.persona) {
                                // Actor is spawned in Rust but not yet prepared/dispatched in SQLite:
                                // likely parked on a dispatch gate PrioritySemaphore. Track its cursor
                                // so any newly arrived operator event promotes its queued waiter immediately.
                                let max_work_seq =
                                    max_seq_by_work.get(&part.work).copied().unwrap_or(0);
                                if part.cursor < max_work_seq {
                                    min_cursor = Some(match min_cursor {
                                        Some(cur) => cur.min(part.cursor),
                                        None => part.cursor,
                                    });
                                    busy_waiting_parts.push((
                                        part.persona,
                                        part.work,
                                        part.cursor,
                                    ));
                                }
                                continue;
                            }
                            let pending: i64 = pending_outbox
                                .get(&part.work)
                                .and_then(|by_actor| by_actor.get(&part.persona))
                                .copied()
                                .unwrap_or(0);
                            let mut ready = !draining
                                && (part.pending_resume.is_some()
                                    || match &part.continuation {
                                        Continuation::Ready { .. } => true,
                                        Continuation::Stop { .. } => false,
                                        Continuation::Wait {
                                            wake_at_unix,
                                            on_peer_settled,
                                            on_peer_publication,
                                            ..
                                        } => {
                                            let wake_at_unix = *wake_at_unix;
                                            let now_ts = now();
                                            let timer_due =
                                                wake_at_unix.is_some_and(|t| t <= now_ts);
                                            let arrived = if timer_due {
                                                true
                                            } else {
                                                let max_work_seq = max_seq_by_work
                                                    .get(&part.work)
                                                    .copied()
                                                    .unwrap_or(0);
                                                let can_fast_skip = part.cursor >= max_work_seq
                                                    && on_peer_settled.is_empty()
                                                    && on_peer_publication.is_empty()
                                                    && part.peer_request_cursors.is_empty();
                                                if can_fast_skip {
                                                    false
                                                } else {
                                                    store::waiting_arrival(db, &part)?
                                                }
                                            };
                                            if !arrived {
                                                if let Some(t) =
                                                    wake_at_unix.filter(|t| *t > now_ts)
                                                {
                                                    scan_next_wake =
                                                        min_timestamp(scan_next_wake, Some(t));
                                                    if t.saturating_sub(now_ts)
                                                        <= NON_WATCH_MAX_TIMER_WAIT_SECS
                                                    {
                                                        scan_short_timer_wake = min_timestamp(
                                                            scan_short_timer_wake,
                                                            Some(t),
                                                        );
                                                    } else {
                                                        scan_deferred_timer_wake = min_timestamp(
                                                            scan_deferred_timer_wake,
                                                            Some(t),
                                                        );
                                                    }
                                                }
                                            }
                                            arrived
                                        }
                                    });
                            if ready {
                                if let Some(recovery) = recovery::pending_for_work(
                                    db,
                                    Some(&part.work),
                                    &part.persona,
                                )? {
                                    let not_before = recovery["not_before_unix"]
                                        .as_i64()
                                        .ok_or_else(|| {
                                            failure("invalid retained inference recovery time")
                                        })?;
                                    if now() < not_before {
                                        ready = false;
                                        scan_next_wake =
                                            min_timestamp(scan_next_wake, Some(not_before));
                                        scan_retry_wake =
                                            min_timestamp(scan_retry_wake, Some(not_before));
                                    }
                                }
                            }
                            if ready {
                                if let Some(not_before) =
                                    recovery::pending_rejection(db, &part.work, &part.persona)?
                                {
                                    ready = false;
                                    scan_next_wake =
                                        min_timestamp(scan_next_wake, Some(not_before));
                                    scan_retry_wake =
                                        min_timestamp(scan_retry_wake, Some(not_before));
                                }
                            }
                            if !shutting_down && (pending > 0 || ready) {
                                // Earlier accepted effects can take time and deliver new events.
                                // Recheck continuation and admission after they settle.
                                let woken_or_resumed = ready
                                    && (part.pending_resume.is_some()
                                        || matches!(part.continuation, Continuation::Wait { .. }));
                                let max_work_seq =
                                    max_seq_by_work.get(&part.work).copied().unwrap_or(0);
                                if part.cursor < max_work_seq {
                                    min_cursor = Some(match min_cursor {
                                        Some(cur) => cur.min(part.cursor),
                                        None => part.cursor,
                                    });
                                }
                                raw_eligible.push((
                                    part.persona,
                                    part.work,
                                    pending == 0 && ready,
                                    pending > 0,
                                    part.cursor,
                                    woken_or_resumed,
                                ));
                            }
                        }
                        let mut max_direct_op_seq: std::collections::HashMap<
                            (String, String),
                            i64,
                        > = std::collections::HashMap::new();
                        let mut max_broadcast_op_seq: std::collections::HashMap<String, i64> =
                            std::collections::HashMap::new();
                        if let Some(min_c) = min_cursor {
                            if let Some(w) = work_filter.as_deref() {
                                let mut stmt = db.prepare_cached(
                                    "SELECT target, seq FROM events
                                     WHERE work = ?1
                                       AND kind IN ('user_message','explicit_resume','human_request_progress','requirements_amended','user_acceptance','activity_reopened','human_role_changed','delegated_consultation','delegated_task_completed')
                                       AND seq > ?2
                                       AND +invocation IS NULL",
                                )?;
                                let mut rows = stmt.query(params![w, min_c])?;
                                while let Some(row) = rows.next()? {
                                    let target: String = row.get(0)?;
                                    let seq: i64 = row.get(1)?;
                                    if target == "*" {
                                        let entry =
                                            max_broadcast_op_seq.entry(w.to_owned()).or_insert(seq);
                                        if seq > *entry {
                                            *entry = seq;
                                        }
                                    } else {
                                        let entry = max_direct_op_seq
                                            .entry((w.to_owned(), target))
                                            .or_insert(seq);
                                        if seq > *entry {
                                            *entry = seq;
                                        }
                                    }
                                }
                            } else {
                                let mut stmt = db.prepare_cached(
                                    "SELECT work, target, seq FROM events
                                     WHERE invocation IS NULL
                                       AND kind IN ('user_message','explicit_resume','human_request_progress','requirements_amended','user_acceptance','activity_reopened','human_role_changed','delegated_consultation','delegated_task_completed')
                                       AND seq > ?1",
                                )?;
                                let mut rows = stmt.query([min_c])?;
                                while let Some(row) = rows.next()? {
                                    let ev_work: String = row.get(0)?;
                                    let target: String = row.get(1)?;
                                    let seq: i64 = row.get(2)?;
                                    if target == "*" {
                                        let entry =
                                            max_broadcast_op_seq.entry(ev_work).or_insert(seq);
                                        if seq > *entry {
                                            *entry = seq;
                                        }
                                    } else {
                                        let entry = max_direct_op_seq
                                            .entry((ev_work, target))
                                            .or_insert(seq);
                                        if seq > *entry {
                                            *entry = seq;
                                        }
                                    }
                                }
                            }
                        }
                        let mut promotions: Vec<(String, u8)> = Vec::new();
                        for (actor, work, cursor) in busy_waiting_parts {
                            let has_direct_op = !max_direct_op_seq.is_empty()
                                && max_direct_op_seq
                                    .get(&(work.clone(), actor.clone()))
                                    .is_some_and(|&s| s > cursor);
                            if has_direct_op {
                                promotions.push((actor, DISPATCH_TIER_DIRECT_OPERATOR));
                            } else if max_broadcast_op_seq
                                .get(&work)
                                .is_some_and(|&s| s > cursor)
                            {
                                promotions.push((actor, DISPATCH_TIER_URGENT_OR_BROADCAST));
                            }
                        }
                        let eligible: Vec<EligibleWorkItem> = raw_eligible
                            .into_iter()
                            .map(
                                |(
                                    actor,
                                    work,
                                    ready_for_decision,
                                    has_pending_outbox,
                                    cursor,
                                    woken_or_resumed,
                                )| {
                                    let has_direct_op = !max_direct_op_seq.is_empty()
                                        && max_direct_op_seq
                                            .get(&(work.clone(), actor.clone()))
                                            .is_some_and(|&s| s > cursor);
                                    let urgency_tier = if has_direct_op {
                                        DISPATCH_TIER_DIRECT_OPERATOR
                                    } else if woken_or_resumed
                                        || max_broadcast_op_seq
                                            .get(&work)
                                            .is_some_and(|&s| s > cursor)
                                    {
                                        DISPATCH_TIER_URGENT_OR_BROADCAST
                                    } else {
                                        DISPATCH_TIER_READY
                                    };
                                    EligibleWorkItem {
                                        actor,
                                        work,
                                        ready_for_decision,
                                        has_pending_outbox,
                                        urgency_tier,
                                    }
                                },
                            )
                            .collect();
                        let mut work_closures = std::collections::HashMap::<String, Value>::new();
                        for (_, work_id, _, _, _) in &orphan_responded {
                            if !work_closures.contains_key(work_id) {
                                let closure = store::head(db, "work", work_id)?
                                    .map(|w| w.body["last_dissolution"].clone())
                                    .unwrap_or(Value::Null);
                                work_closures.insert(work_id.clone(), closure);
                            }
                        }
                        for item in &eligible {
                            if !work_closures.contains_key(&item.work) {
                                let closure = store::required(db, "work", &item.work)?.body
                                    ["last_dissolution"]
                                    .clone();
                                work_closures.insert(item.work.clone(), closure);
                            }
                        }
                        Ok(DriveScanOutcome::Ready(DriveScanData {
                            version,
                            next_finish_requested,
                            shutting_down,
                            draining,
                            scan_next_wake,
                            scan_retry_wake,
                            scan_short_timer_wake,
                            scan_deferred_timer_wake,
                            orphan_responded,
                            eligible,
                            promotions,
                            work_closures,
                        }))
                    });
                    Ok((tree_in, outcome))
                })
                .await?;
            tree = tree_back;
            match scan_outcome {
                Ok(DriveScanOutcome::NewTreeChildren(added)) => {
                    pending_child_recoveries.extend(added);
                    last_data_version = None;
                    continue;
                }
                Ok(DriveScanOutcome::Ready(data)) => Some(data),
                Err(err) if is_transient_sqlite_busy(&err) => {
                    drop(err);
                    last_data_version = None;
                    tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                    continue;
                }
                Err(err) => return Err(err),
            }
        };
        if let Some(scan) = scan_data {
            let version = scan.version;
            finish_requested = scan.next_finish_requested;
            let finish_now =
                finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
            let shutting_down =
                scan.shutting_down || finish_now || crate::process_control::signal().is_some();
            if shutting_down {
                let _ = finish_tx.send(true);
            }
            let draining = scan.draining;
            next_wake = scan.scan_next_wake;
            let scan_retry_wake = scan.scan_retry_wake;
            let scan_short_timer_wake = scan.scan_short_timer_wake;
            let scan_deferred_timer_wake = scan.scan_deferred_timer_wake;
            let work_closures = scan.work_closures;
            for (actor, tier) in scan.promotions {
                promote_dispatch_waiter(&actor, tier);
            }
            let mut eligible = scan.eligible;
            let mut demoted_tier1_actors: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            if !actor_tier1_streak.is_empty() {
                let mut flags: std::collections::HashMap<&str, (bool, bool)> =
                    std::collections::HashMap::new();
                for item in &eligible {
                    if actor_tier1_streak
                        .get(item.actor.as_str())
                        .copied()
                        .unwrap_or(0)
                        < 2
                    {
                        continue;
                    }
                    let entry = flags.entry(item.actor.as_str()).or_insert((false, false));
                    if item.urgency_tier == DISPATCH_TIER_URGENT_OR_BROADCAST {
                        entry.0 = true;
                    } else if item.urgency_tier == DISPATCH_TIER_READY {
                        entry.1 = true;
                    }
                }
                for (actor_name, (has_t1, has_t2)) in flags {
                    if has_t1 && has_t2 {
                        demoted_tier1_actors.insert(actor_name.to_owned());
                    }
                }
            }
            // Priority-aware KV-locality wave scheduling: incoming direct operator events
            // (Tier 0) and woken waits / broadcast operator events (Tier 1, with per-actor
            // anti-starvation against Tier 2) run ahead of ordinary Ready turns (Tier 2),
            // while keeping an active cohort hot in VRAM within each tier for up to
            // KV_COHORT_WAVE_TURNS (2) consecutive turns with zero comparator allocations.
            eligible.sort_by_key(|item| {
                let effective_tier = if item.urgency_tier == DISPATCH_TIER_URGENT_OR_BROADCAST
                    && demoted_tier1_actors.contains(item.actor.as_str())
                {
                    DISPATCH_TIER_READY + 1
                } else {
                    item.urgency_tier
                };
                let (turns, last_order) = served
                    .get(item.actor.as_str())
                    .and_then(|by_work| by_work.get(item.work.as_str()))
                    .copied()
                    .unwrap_or((0, 0));
                let wave = turns / KV_COHORT_WAVE_TURNS;
                let mid_wave_priority = u8::from(turns % KV_COHORT_WAVE_TURNS == 0);
                (effective_tier, wave, mid_wave_priority, last_order)
            });
            if !shutting_down {
                for (call_id, task_work, task_actor, snapshot_digest, has_pending) in
                    scan.orphan_responded
                {
                    if finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                        let _ = finish_tx.send(true);
                        break;
                    }
                    if busy.contains_key(&task_actor) {
                        continue;
                    }
                    let prior_closure = work_closures
                        .get(&task_work)
                        .cloned()
                        .unwrap_or(Value::Null);
                    busy.insert(task_actor.clone(), task_work.clone());
                    let owner_entry = (
                        task_actor.clone(),
                        task_work.clone(),
                        prior_closure.clone(),
                    );
                    let root = root.clone();
                    let handle = tasks.spawn(async move {
                        let result = async {
                            let mut worker_store = AsyncStore::open(&root).await?;
                            let queued_external = adopt_orphaned_responded(
                                &mut worker_store,
                                &task_work,
                                &task_actor,
                                &call_id,
                                &snapshot_digest,
                            )
                            .await?;
                            if has_pending || queued_external {
                                effects_with_store(&mut worker_store, &task_actor, &task_work)
                                    .await?;
                            }
                            Ok::<(), super::Error>(())
                        }
                        .await;
                        (task_actor, task_work, prior_closure, result)
                    });
                    task_owners.insert(handle.id(), owner_entry);
                }
                let session = owner.as_ref().map(|o| o.id.as_str());
                for EligibleWorkItem {
                    actor: task_actor,
                    work: task_work,
                    ready_for_decision: ready,
                    has_pending_outbox: has_pending,
                    urgency_tier,
                } in eligible
                {
                    if finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                        let _ = finish_tx.send(true);
                        break;
                    }
                    if busy.contains_key(&task_actor) {
                        continue;
                    }
                    let prior_closure = work_closures
                        .get(&task_work)
                        .cloned()
                        .unwrap_or(Value::Null);
                    busy.insert(task_actor.clone(), task_work.clone());
                    match urgency_tier {
                        DISPATCH_TIER_URGENT_OR_BROADCAST => {
                            let streak = actor_tier1_streak
                                .entry(task_actor.clone())
                                .or_insert(0);
                            *streak = streak.saturating_add(1);
                        }
                        DISPATCH_TIER_READY => {
                            actor_tier1_streak.insert(task_actor.clone(), 0);
                        }
                        _ => {}
                    }
                    scheduling_order = scheduling_order
                        .checked_add(1)
                        .ok_or_else(|| failure("scheduler order overflow"))?;
                    let served_entry = served
                        .entry(task_actor.clone())
                        .or_default()
                        .entry(task_work.clone())
                        .or_insert((0, 0));
                    served_entry.0 = served_entry.0.saturating_add(1);
                    served_entry.1 = scheduling_order;
                    let owner_entry = (
                        task_actor.clone(),
                        task_work.clone(),
                        prior_closure.clone(),
                    );
                    let root = root.clone();
                    let session = session.map(str::to_owned);
                    let task_shutdown_rx = finish_rx.clone();
                    let handle = tasks.spawn(async move {
                        let result = async {
                            let mut worker_store = AsyncStore::open(&root).await?;
                            let queued_external = if ready {
                                decision(
                                    &mut worker_store,
                                    &task_work,
                                    &task_actor,
                                    session.as_deref(),
                                    Some(task_shutdown_rx),
                                    urgency_tier,
                                )
                                .await?
                            } else {
                                false
                            };
                            if has_pending || queued_external {
                                effects_with_store(&mut worker_store, &task_actor, &task_work)
                                    .await?;
                            }
                            Ok::<(), super::Error>(())
                        }
                        .await;
                        (task_actor, task_work, prior_closure, result)
                    });
                    task_owners.insert(handle.id(), owner_entry);
                }
            }
            if let Some(owner) = &mut owner {
                owner.update_workers_async(&busy).await;
            }
            let finish_now =
                finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
            let shutting_down = shutting_down || finish_now;
            if finish_now {
                let _ = finish_tx.send(true);
            }
            last_data_version = Some(version);
            let non_watch_wait_wake = min_timestamp(scan_retry_wake, scan_short_timer_wake);
            if tasks.is_empty()
                && pending_leftover_cleanups.is_empty()
                && !draining
                && !shutting_down
                && !finish_now
                && !watch
                && non_watch_wait_wake.is_none()
            {
                match store.run(|s| data_version(&s.db)).await {
                    Ok(current_version) if current_version != version => {
                        last_data_version = None;
                        continue;
                    }
                    Ok(_) => {}
                    Err(err) if is_transient_sqlite_busy(&err) => {
                        drop(err);
                        last_data_version = None;
                        tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
            if tasks.is_empty()
                && pending_leftover_cleanups.is_empty()
                && ((draining && !watch)
                    || (!watch && non_watch_wait_wake.is_none())
                    || shutting_down)
            {
                if !watch && !shutting_down && !draining {
                    if let Some(earliest) = scan_deferred_timer_wake {
                        let remaining_seconds = earliest.saturating_sub(now()).max(0);
                        emit_runner_jsonl(json!({
                            "event": "runner_deferred_timers",
                            "earliest_wake_at_unix": earliest,
                            "remaining_seconds": remaining_seconds,
                            "non_watch_max_timer_wait_seconds": NON_WATCH_MAX_TIMER_WAIT_SECS,
                        }));
                    }
                }
                break;
            }
            // In a quiet workspace, wait for a commit or the earliest actual timer
            // without repeatedly decoding every participation, outcome and request.
            if tasks.is_empty() {
                if !pending_leftover_cleanups.is_empty() {
                    last_data_version = None;
                    continue;
                }
                if last_checkpoint.elapsed() >= std::time::Duration::from_secs(30) {
                    let _ = store
                        .run(|s| {
                            let _ = s.checkpoint_passive();
                            Ok(())
                        })
                        .await;
                    last_checkpoint = std::time::Instant::now();
                }
                let mut prev_poll_unix = now();
                loop {
                    match store.run(|s| data_version(&s.db)).await {
                        Ok(current_version) if current_version != version => break,
                        Ok(_) => {}
                        Err(err) if is_transient_sqlite_busy(&err) => {
                            drop(err);
                            tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                            break;
                        }
                        Err(err) => return Err(err),
                    }
                    let poll_now = now();
                    if poll_now < prev_poll_unix
                        || !next_wake.is_none_or(|t| poll_now < t)
                        || finish
                            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                        || crate::process_control::signal().is_some()
                    {
                        break;
                    }
                    prev_poll_unix = poll_now;
                    if last_checkpoint.elapsed() >= std::time::Duration::from_secs(30) {
                        let _ = store
                            .run(|s| {
                                let _ = s.checkpoint_passive();
                                Ok(())
                            })
                            .await;
                        last_checkpoint = std::time::Instant::now();
                    }
                    tokio::select! {
                        _ = wakeup.notified() => {}
                        _ = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
                    }
                }
                last_data_version = None;
                continue;
            }
        }
        tokio::select! {
            Some(joined)=tasks.join_next_with_id(),if !tasks.is_empty()=>{
                last_data_version = None;
                let failed: Option<(String, String, Value, String, bool)> = match joined {
                    Ok((id, (actor, work, prior_closure, result))) => {
                        task_owners.remove(&id);
                        busy.remove(&actor);
                        match result {
                            Ok(()) => None,
                            Err(e) => {
                                let is_busy = is_transient_sqlite_busy(&e);
                                Some((actor, work, prior_closure, e.to_string(), is_busy))
                            }
                        }
                    }
                    Err(join_err) => {
                        let id = join_err.id();
                        task_owners.remove(&id).map(|(actor, work, prior_closure)| {
                            busy.remove(&actor);
                            (
                                actor,
                                work,
                                prior_closure,
                                format!("worker task panicked or aborted: {join_err}"),
                                false,
                            )
                        })
                    }
                };
                if let Some((actor, work, prior_closure, raw_error_msg, is_busy)) = failed {
                    if is_busy {
                        // Never auto-pause a persona on transient SQLite lock contention;
                        // clean non-responded leftovers without pausing and retry on the next scan.
                        match cleanup_worker_leftovers_async(&mut store, &root, &work, &actor, false).await {
                            Ok(cleaned_calls) => {
                                if !cleaned_calls.is_empty() {
                                    emit_runner_jsonl(json!({
                                        "event": "stale_invocation_cleaned",
                                        "work": work,
                                        "actor": actor,
                                        "invocations": cleaned_calls,
                                    }));
                                }
                            }
                            Err(err) if is_transient_sqlite_busy(&err) => {
                                drop(err);
                                pending_leftover_cleanups
                                    .entry((work.clone(), actor.clone()))
                                    .or_insert(false);
                            }
                            Err(err) => return Err(err),
                        }
                        emit_runner_jsonl(json!({
                            "event": "worker_transient_sqlite_busy",
                            "work": work,
                            "actor": actor,
                            "error": sanitize_user_facing_error(&raw_error_msg),
                        }));
                        last_data_version = None;
                        tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                        continue;
                    }
                    let error_msg = {
                        let raw = raw_error_msg.clone();
                        store
                            .run(move |s| Ok(sanitize_user_facing_error_for_db(&s.db, &raw)))
                            .await?
                    };
                    let work_tx = work.clone();
                    let actor_tx = actor.clone();
                    let prior_closure_tx = prior_closure.clone();
                    let error_msg_tx = error_msg.clone();
                    let (event, cleaned_calls): (Option<&'static str>, Vec<String>) = store
                        .retry_busy_tx(move |db| {
                            let activity = store::required(db, "work", &work_tx)?;
                            let ended = activity.body["phase"] == "dissolved"
                                || activity.body["last_dissolution"] != prior_closure_tx;
                            let externally_stopped = crate::process_control::signal().is_some()
                                || store::stopped(db, &work_tx, &actor_tx)?.is_some();
                            let cleaned_calls = cleanup_worker_invocations_tx(
                                db,
                                &work_tx,
                                &actor_tx,
                                !ended && externally_stopped,
                            )?;
                            reconcile_dispatched_outbox(
                                db,
                                Some(&work_tx),
                                Some(&actor_tx),
                                !ended && externally_stopped,
                            )?;
                            if ended {
                                store::event(
                                    db,
                                    &work_tx,
                                    "runtime",
                                    &actor_tx,
                                    "activity_execution_ended",
                                    &json!({"error":error_msg_tx,"automatic_retry":false,"dissolution":activity.body["last_dissolution"]}),
                                    None,
                                )?;
                                return Ok((Some("activity_execution_ended"), cleaned_calls));
                            }
                            if externally_stopped {
                                return Ok((None, cleaned_calls));
                            }
                            pause(db, &actor_tx, &error_msg_tx, None)?;
                            store::event(
                                db,
                                &work_tx,
                                "runtime",
                                &actor_tx,
                                "runner_failure",
                                &json!({"error":error_msg_tx,"automatic_retry":false,"dissolution":activity.body["last_dissolution"]}),
                                None,
                            )?;
                            Ok((Some("runner_failure"), cleaned_calls))
                        })
                        .await?;
                    remove_live_progress_batch_async(&root, cleaned_calls).await;
                    if let Some(event) = event {
                        if event == "runner_failure" {
                            invalidate_workspace_control_cache(&root);
                        }
                        emit_runner_jsonl(json!({
                            "event": if event == "runner_failure" { "persona_paused" } else { event },
                            "work": work,
                            "actor": actor,
                            "reason": error_msg,
                        }));
                    }
                }
            },
            _ = wakeup.notified() => {
                last_data_version = None;
            },
            _=tokio::time::sleep(std::time::Duration::from_millis(200))=>{},
        }
    }
    store
        .run(|s| {
            let _ = s.checkpoint_truncate();
            s.status()
        })
        .await
}
