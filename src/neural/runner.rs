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
use returned_file::ReturnedFile;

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
            + usize::from(self.local_llm.is_some())
            + usize::from(self.colab_cli.is_some());
        if active_routes > 1 {
            return Err(failure(
                "Workspace runtime configuration specifies multiple mutually exclusive provider routes",
            ));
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

struct LocalLlmDispatchGate {
    heavy_dispatch: tokio::sync::Mutex<()>,
    semaphore: tokio::sync::Semaphore,
    configured_permits: std::sync::Mutex<usize>,
    startup: tokio::sync::Mutex<()>,
    lifecycle: tokio::sync::RwLock<()>,
}

struct LocalLlmDispatchGuard {
    _lifecycle: tokio::sync::RwLockReadGuard<'static, ()>,
    _permit: tokio::sync::SemaphorePermit<'static>,
    heavy: Option<tokio::sync::MutexGuard<'static, ()>>,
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
                semaphore: tokio::sync::Semaphore::new(permits),
                configured_permits: std::sync::Mutex::new(permits),
                startup: tokio::sync::Mutex::new(()),
                lifecycle: tokio::sync::RwLock::new(()),
            }
        })
    }

    fn sync_permits(&self, desired: usize) {
        let desired = desired.clamp(1, 16);
        let mut current = self
            .configured_permits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if desired > *current {
            self.semaphore.add_permits(desired - *current);
            *current = desired;
        } else if desired < *current {
            let mut removed = 0;
            for _ in 0..(*current - desired) {
                if let Ok(permit) = self.semaphore.try_acquire() {
                    permit.forget();
                    removed += 1;
                } else {
                    break;
                }
            }
            *current -= removed;
        }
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

#[derive(Clone)]
struct CachedWorkspaceStopState {
    refreshed_at: std::time::Instant,
    global_stopped: bool,
    dissolved_works: std::collections::HashSet<String>,
    stopped_scopes: std::collections::HashSet<String>,
}

impl CachedWorkspaceStopState {
    fn is_stopped(&self, work: &str, actor: &str) -> bool {
        self.global_stopped
            || self.dissolved_works.contains(work)
            || self.stopped_scopes.contains(&format!("work:{work}"))
            || self.stopped_scopes.contains(&format!("persona:{actor}"))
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
    let key = canonical_state_root(root);
    let map = WORKSPACE_CONTROL_CACHES
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(&key) {
        return Arc::clone(existing);
    }
    if guard.len() > 64 {
        guard.clear();
    }
    let entry = Arc::new(WorkspaceControlCache::new());
    guard.insert(key, Arc::clone(&entry));
    entry
}

fn snapshot_workspace_controls(db: &rusqlite::Connection) -> Result<CachedWorkspaceStopState> {
    let mut global_stopped = false;
    let mut stopped_scopes = std::collections::HashSet::new();
    {
        let mut stmt = db.prepare_cached("SELECT scope FROM controls WHERE state != 'running'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let scope: String = row.get(0)?;
            if scope == "global" {
                global_stopped = true;
            } else {
                stopped_scopes.insert(scope);
            }
        }
    }
    let mut dissolved_works = std::collections::HashSet::new();
    {
        let mut stmt = db.prepare_cached(
            "SELECT h.id FROM heads h JOIN objects o ON o.digest = h.digest
             WHERE h.kind = 'work'
               AND json_extract(CAST(o.bytes AS TEXT), '$.phase') = 'dissolved'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            dissolved_works.insert(row.get::<_, String>(0)?);
        }
    }
    Ok(CachedWorkspaceStopState {
        refreshed_at: std::time::Instant::now(),
        global_stopped,
        dissolved_works,
        stopped_scopes,
    })
}

fn refresh_workspace_control_cache_from_db(root: &Path, db: &rusqlite::Connection) {
    if let Ok(snapshot) = snapshot_workspace_controls(db) {
        let cache = workspace_control_cache(root);
        let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(snapshot);
    }
}

fn invalidate_workspace_control_cache(root: &Path) {
    let cache = workspace_control_cache(root);
    let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

pub(super) fn notify_control_change(root: &Path) {
    invalidate_workspace_control_cache(root);
    notify_workspace_wakeup(root);
}

async fn control_stopped_async(root: &Path, work: &str, actor: &str) -> bool {
    if crate::process_control::signal().is_some() {
        return true;
    }
    let cache = workspace_control_cache(root);
    {
        let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            if cached.refreshed_at.elapsed() < CONTROL_STOP_CACHE_TTL {
                return cached.is_stopped(work, actor);
            }
        }
    }
    // Singleflight refresh per workspace so concurrent waiting personas share one read per TTL.
    let _refresh_guard = cache.refresh_lock.lock().await;
    {
        let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            if cached.refreshed_at.elapsed() < CONTROL_STOP_CACHE_TTL {
                return cached.is_stopped(work, actor);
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
            let stopped = snapshot.is_stopped(work, actor);
            let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(snapshot);
            stopped
        }
        Ok(Ok(None)) => {
            // Busy: fall back to last known cached stop status (or false if none).
            let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().is_some_and(|c| c.is_stopped(work, actor))
        }
        Ok(Err(())) => true,
        Err(_) => false,
    }
}

async fn acquire_local_llm_guard(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    prompt_bytes: usize,
    is_background_assessment: bool,
) -> Result<LocalLlmDispatchGuard> {
    if control_stopped_async(root, work, actor).await {
        return Err(failure("control stopped before provider dispatch"));
    }
    let endpoint_for_init = resolve_local_endpoint_for_gate(cfg, settings);
    let (gate, needs_heavy_pacing) = tokio::task::spawn_blocking(move || {
        let ep = endpoint_for_init.as_deref();
        let gate = LocalLlmDispatchGate::global(ep);
        gate.sync_permits(desired_local_llm_permits(ep));
        let heavy = prompt_bytes >= CONSTRAINED_GPU_HEAVY_PROMPT_BYTES
            && local_llm_is_constrained_gpu(ep);
        (gate, heavy)
    })
    .await
    .map_err(|e| failure(format!("local LLM semaphore init failed: {e}")))?;

    if is_background_assessment && gate.semaphore.available_permits() == 0 {
        // Yield briefly before acquiring locks so live persona decisions enter the queue ahead of shadow assessments.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    }

    let heavy_guard = if needs_heavy_pacing {
        let heavy_fut = gate.heavy_dispatch.lock();
        tokio::pin!(heavy_fut);
        let guard = loop {
            tokio::select! {
                g = &mut heavy_fut => break g,
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if control_stopped_async(root, work, actor).await {
                        return Err(failure("control stopped before provider dispatch"));
                    }
                }
            }
        };
        Some(guard)
    } else {
        None
    };
    let acquire = gate.semaphore.acquire();
    tokio::pin!(acquire);
    let permit = loop {
        tokio::select! {
            p = &mut acquire => {
                break p.map_err(|_| failure("local LLM dispatch semaphore closed"))?;
            }
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(failure("control stopped before provider dispatch"));
                }
            }
        }
    };

    let read_fut = gate.lifecycle.read();
    tokio::pin!(read_fut);
    let read_guard = loop {
        tokio::select! {
            g = &mut read_fut => break g,
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(failure("control stopped before provider dispatch"));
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
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if control_stopped_async(root, work, actor).await {
                        return Err(failure("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    if !needs_start {
        return Ok(LocalLlmDispatchGuard {
            _lifecycle: read_guard,
            _permit: permit,
            heavy: heavy_guard,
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
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(failure("control stopped before provider dispatch"));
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
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if control_stopped_async(root, work, actor).await {
                        return Err(failure("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    if !still_needs_start {
        let read_guard = gate.lifecycle.read().await;
        drop(startup_guard);
        return Ok(LocalLlmDispatchGuard {
            _lifecycle: read_guard,
            _permit: permit,
            heavy: heavy_guard,
        });
    }

    // Drain all in-flight local streams via the exclusive lifecycle lock before
    // starting or switching llama-server so concurrent personas are never killed mid-stream.
    let write_fut = gate.lifecycle.write();
    tokio::pin!(write_fut);
    let write_guard = loop {
        tokio::select! {
            g = &mut write_fut => break g,
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(failure("control stopped before provider dispatch"));
                }
            }
        }
    };

    invalidate_endpoint_probed_healthy("local:");
    ensure_local_llm_ready(root, work, actor, invocation, cfg, settings).await?;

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
        _lifecycle: read_guard,
        _permit: permit,
        heavy: heavy_guard,
    })
}

struct CancelBridgeGuard(Arc<std::sync::atomic::AtomicBool>);
impl Drop for CancelBridgeGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

async fn ensure_local_llm_ready(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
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
    let watcher = tokio::task::spawn_blocking(move || {
        let watch_store = Store::open(&watch_root).ok();
        while !done_watch.load(std::sync::atomic::Ordering::Acquire) {
            if crate::process_control::signal().is_some()
                || watch_store
                    .as_ref()
                    .is_some_and(|s| control_observation(s, &watch_work, &watch_actor).is_some())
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
        Some(cancel),
    )
    .await;
    done.store(true, std::sync::atomic::Ordering::Release);
    let _ = watcher.await;
    result.map_err(failure)?;
    Ok(())
}

struct ColabCliDispatchGate {
    heavy_dispatch: tokio::sync::Mutex<()>,
    semaphore: tokio::sync::Semaphore,
    configured_permits: std::sync::Mutex<usize>,
    startup: tokio::sync::Mutex<()>,
    lifecycle: tokio::sync::RwLock<()>,
}

struct ColabCliDispatchGuard {
    _lifecycle: tokio::sync::RwLockReadGuard<'static, ()>,
    _permit: tokio::sync::SemaphorePermit<'static>,
    heavy: Option<tokio::sync::MutexGuard<'static, ()>>,
}

impl ColabCliDispatchGuard {
    fn release_heavy(&mut self) {
        self.heavy = None;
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
        // Continuous-batching backends (vLLM, vLLM-TPU, SGLang, SGLang-JAX) schedule queued
        // requests as soon as a sequence slot finishes; keeping extra queued requests in flight
        // eliminates dead-air handoff gaps between turns.
        (slots + 2).min(slots * 2).clamp(2, 16)
    } else if engine == crate::colab_cli::ColabServingEngine::LlamaServer && slots >= 2 {
        // Multi-slot llama-server (`--cont-batching`) benefits from +1 queued request;
        // keep 1-slot engines conservative so queued HTTP requests do not time out.
        (slots + 1).clamp(2, 16)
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
                semaphore: tokio::sync::Semaphore::new(permits),
                configured_permits: std::sync::Mutex::new(permits),
                startup: tokio::sync::Mutex::new(()),
                lifecycle: tokio::sync::RwLock::new(()),
            }
        })
    }

    fn sync_permits(&self, desired: usize) {
        let desired = desired.clamp(1, 16);
        let mut current = self
            .configured_permits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if desired > *current {
            self.semaphore.add_permits(desired - *current);
            *current = desired;
        } else if desired < *current {
            let mut removed = 0;
            for _ in 0..(*current - desired) {
                if let Ok(permit) = self.semaphore.try_acquire() {
                    permit.forget();
                    removed += 1;
                } else {
                    break;
                }
            }
            *current -= removed;
        }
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

fn apply_colab_recovery_jitter(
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

enum ColabRecoveryOutcome {
    Scheduled,
    Exhausted,
    NotEligible,
}

fn schedule_colab_pre_dispatch_recovery(
    store: &mut Store,
    work: &str,
    actor: &str,
    call_id: &str,
    raw_error: &str,
    clean_error: &str,
    cooldown_remaining: std::time::Duration,
    probe: bool,
) -> Result<ColabRecoveryOutcome> {
    if probe || !is_transient_colab_setup_error(raw_error) {
        return Ok(ColabRecoveryOutcome::NotEligible);
    }
    let http_status = extract_colab_http_status(raw_error);
    let min_cooldown_wait = if cooldown_remaining.is_zero() {
        0_i64
    } else {
        i64::try_from(cooldown_remaining.as_millis().saturating_add(999) / 1000)
            .unwrap_or(60)
            .saturating_add(1)
    };
    let scheduled_meta = retry_busy_transaction(store, |db| {
        if crate::process_control::signal().is_some()
            || store::stopped(db, work, actor)?.is_some()
        {
            return Ok(None);
        }
        let untouched: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM invocations
                WHERE id=?1 AND work=?2 AND actor=?3 AND state='prepared' AND response IS NULL
             )
             AND NOT EXISTS(SELECT 1 FROM versions WHERE invocation=?1)
             AND NOT EXISTS(SELECT 1 FROM outbox WHERE invocation=?1)",
            params![call_id, work, actor],
            |row| row.get(0),
        )?;
        if !untouched {
            return Ok(None);
        }

        let previous_inv: Option<(String, String)> = db
            .query_row(
                "SELECT id, work FROM invocations
                 WHERE actor=?1
                   AND id NOT LIKE 'appr-%' AND id NOT LIKE 'probe-%'
                   AND state NOT GLOB 'probe_*'
                   AND state NOT IN ('abandoned_preparation', 'canceled_response')
                   AND rowid < (SELECT rowid FROM invocations WHERE id=?2)
                 ORDER BY rowid DESC LIMIT 1",
                params![actor, call_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (prev_consecutive, prev_pre_dispatch) = match previous_inv {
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
                        let reset_prev = recovery::operator_reset_seq(db, &prev_work, actor)?;
                        let reset_cur = if prev_work == work {
                            reset_prev
                        } else {
                            recovery::operator_reset_seq(db, work, actor)?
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
        let delay_seconds =
            apply_colab_recovery_jitter(base_delay, actor, call_id, consecutive_failures);
        let current_unix = now();
        let not_before_unix = current_unix
            .checked_add(delay_seconds)
            .ok_or_else(|| failure("inference recovery time overflow"))?;

        let receipt = store::put(
            db,
            &json!({
                "error": clean_error,
                "dispatch_observation": "Colab bridge setup failed before provider dispatch; fresh inference scheduled after backoff",
                "http_status": http_status,
            }),
        )?;
        let changed = db.execute(
            "UPDATE invocations SET state='provider_failed', receipt=?2, updated=?3
             WHERE id=?1 AND state='prepared'",
            params![call_id, receipt, current_unix],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        store::event(
            db,
            work,
            "runtime",
            actor,
            "inference_recovery_scheduled",
            &json!({
                "failed_invocation": call_id,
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
            }),
            Some(call_id),
        )?;
        store::event(
            db,
            work,
            "runtime",
            actor,
            "provider_failure",
            &json!({
                "invocation": call_id,
                "error": clean_error,
                "receipt": format!("object:{receipt}"),
                "automatic_retry": true,
                "fresh_inference_scheduled": true,
                "stage": "colab_pre_dispatch",
            }),
            Some(call_id),
        )?;
        Ok(Some(Ok((pre_dispatch_failures, delay_seconds, not_before_unix))))
    })?;
    match scheduled_meta {
        None => Ok(ColabRecoveryOutcome::NotEligible),
        Some(Err(outcome)) => Ok(outcome),
        Some(Ok((pre_dispatch_failures, delay_seconds, not_before_unix))) => {
            emit_runner_jsonl(json!({
                "event": "colab_cli_setup",
                "actor": actor,
                "invocation": call_id,
                "stage": "retry_scheduled",
                "message": format!(
                    "Transient Colab setup failure (attempt {pre_dispatch_failures}/{MAX_COLAB_PRE_DISPATCH_RETRIES}); retrying in {delay_seconds}s: {clean_error}"
                ),
                "pct": Value::Null,
                "attempt": pre_dispatch_failures,
                "max_attempts": MAX_COLAB_PRE_DISPATCH_RETRIES,
                "delay_seconds": delay_seconds,
                "not_before_unix": not_before_unix,
            }));
            Ok(ColabRecoveryOutcome::Scheduled)
        }
    }
}

async fn acquire_colab_cli_guard(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
    prompt_bytes: usize,
    is_background_assessment: bool,
) -> std::result::Result<ColabCliDispatchGuard, ColabSetupFailure> {
    if control_stopped_async(root, work, actor).await {
        return Err(ColabSetupFailure::plain(
            "control stopped before provider dispatch",
        ));
    }
    let colab_target = resolve_colab_target(cfg, settings)?;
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
    let (gate, needs_heavy_pacing) = tokio::task::spawn_blocking(move || {
        let gate = ColabCliDispatchGate::global(colab_cfg.as_ref());
        gate.sync_permits(desired_colab_cli_permits(colab_cfg.as_ref()));
        let heavy = prompt_bytes >= CONSTRAINED_GPU_HEAVY_PROMPT_BYTES
            && colab_is_constrained_gpu(colab_cfg.as_ref());
        (gate, heavy)
    })
    .await
    .map_err(|e| {
        ColabSetupFailure::plain(format!("Google Colab CLI semaphore init failed: {e}"))
    })?;

    if is_background_assessment && gate.semaphore.available_permits() == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    }

    // Strict lock ordering: heavy_dispatch -> semaphore -> lifecycle.
    // On constrained single-GPU backends (e.g. T4 16GB), serialize heavy prompts
    // (>= 64 KiB / ~16K+ tokens) so multiple 30K-token prefills never collide and
    // trigger bridge/proxy 502s, while allowing normal prompts & appraisals to batch.
    let heavy_guard = if needs_heavy_pacing {
        let heavy_fut = gate.heavy_dispatch.lock();
        tokio::pin!(heavy_fut);
        let guard = loop {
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
        Some(guard)
    } else {
        None
    };
    let acquire = gate.semaphore.acquire();
    tokio::pin!(acquire);
    let permit = loop {
        tokio::select! {
            p = &mut acquire => {
                break p.map_err(|_| ColabSetupFailure::plain("Google Colab CLI dispatch semaphore closed"))?;
            }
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

    let read_fut = gate.lifecycle.read();
    tokio::pin!(read_fut);
    let read_guard = loop {
        tokio::select! {
            g = &mut read_fut => break g,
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

    let needs_start = {
        let probe_fut = colab_cli_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => {
                    break res.map_err(|e| ColabSetupFailure::plain(e.to_string()))?;
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if control_stopped_async(root, work, actor).await {
                        return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                    }
                }
            }
        }
    };
    if !needs_start {
        clear_colab_setup_failure();
        return Ok(ColabCliDispatchGuard {
            _lifecycle: read_guard,
            _permit: permit,
            heavy: heavy_guard,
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

    let still_needs_start = {
        let probe_fut = colab_cli_needs_start(cfg, settings);
        tokio::pin!(probe_fut);
        loop {
            tokio::select! {
                res = &mut probe_fut => {
                    break res.map_err(|e| ColabSetupFailure::plain(e.to_string()))?;
                }
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if control_stopped_async(root, work, actor).await {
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
            _lifecycle: read_guard,
            _permit: permit,
            heavy: heavy_guard,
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
            _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                if control_stopped_async(root, work, actor).await {
                    return Err(ColabSetupFailure::plain("control stopped before provider dispatch"));
                }
            }
        }
    };

    invalidate_endpoint_probed_healthy("colab:");
    ensure_colab_cli_ready(root, work, actor, invocation, cfg, settings).await?;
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
        _lifecycle: read_guard,
        _permit: permit,
        heavy: heavy_guard,
    })
}

async fn ensure_colab_cli_ready(
    root: &Path,
    work: &str,
    actor: &str,
    invocation: Option<&str>,
    cfg: &Config,
    settings: &provider::DirectSettings,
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
                _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                    if control_stopped_async(root, work, actor).await {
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
    let watcher = tokio::task::spawn_blocking(move || {
        let watch_store = Store::open(&watch_root).ok();
        while !done_watch.load(std::sync::atomic::Ordering::Acquire) {
            if crate::process_control::signal().is_some()
                || watch_store
                    .as_ref()
                    .is_some_and(|s| control_observation(s, &watch_work, &watch_actor).is_some())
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
                return Err(ColabSetupFailure {
                    raw_error,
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
    if let Some(path) = &config.openrouter_key_file {
        if config.auth_route.is_some()
            || config.platform_key_file.is_some()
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

enum ControlPoll {
    Running,
    Stopped,
    Busy,
}

fn poll_control_stopped(db: &rusqlite::Connection, work: &str, actor: &str) -> ControlPoll {
    if crate::process_control::signal().is_some() {
        return ControlPoll::Stopped;
    }
    match store::stopped(db, work, actor) {
        Ok(Some(_)) => ControlPoll::Stopped,
        Ok(None) => ControlPoll::Running,
        Err(ref err) if is_transient_sqlite_busy(err) => ControlPoll::Busy,
        Err(_) => ControlPoll::Stopped,
    }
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

async fn retry_busy_store_async<T>(
    store: &mut Store,
    mut f: impl FnMut(&mut Store) -> Result<T>,
) -> Result<T> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 1..=MAX_ATTEMPTS {
        let err = match f(store) {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS {
            drop(err);
            tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
            continue;
        }
        return Err(err);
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

async fn retry_busy_transaction_async<T>(
    store: &mut Store,
    mut f: impl FnMut(&rusqlite::Transaction<'_>) -> Result<T>,
) -> Result<T> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 1..=MAX_ATTEMPTS {
        let err = match store.transaction(|db| f(db)) {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        if is_transient_sqlite_busy(&err) && attempt < MAX_ATTEMPTS {
            drop(err);
            tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
            continue;
        }
        return Err(err);
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

async fn retry_busy_transaction_once_async<T>(
    store: &mut Store,
    f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
) -> Result<T> {
    const MAX_ATTEMPTS: usize = 8;
    let mut f = Some(f);
    for attempt in 1..=MAX_ATTEMPTS {
        let boxed: super::Error = match store
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        {
            Ok(tx) => {
                let value = (f.take().expect("transaction closure called once"))(&tx)?;
                tx.commit()?;
                return Ok(value);
            }
            Err(err) => err.into(),
        };
        if is_transient_sqlite_busy(&boxed) && attempt < MAX_ATTEMPTS {
            drop(boxed);
            tokio::time::sleep(sqlite_busy_backoff_duration(attempt, 40, 250)).await;
            continue;
        }
        return Err(boxed);
    }
    unreachable!("MAX_ATTEMPTS >= 1")
}

fn retry_invocation_cleanup(
    store: &mut Store,
    call_id: &str,
    target_state: &'static str,
    sql: &str,
) -> Result<()> {
    const MAX_ATTEMPTS: usize = 8;
    let mut last_err = None;
    let mut attempts = 0;
    for attempt in 1..=MAX_ATTEMPTS {
        attempts = attempt;
        match store.transaction(|db| {
            db.execute(sql, params![call_id, now()])?;
            Ok(())
        }) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let busy = is_transient_sqlite_busy(&err);
                let should_retry = attempt < MAX_ATTEMPTS && (busy || attempt < 3);
                last_err = Some(err);
                if should_retry {
                    let delay = if busy {
                        sqlite_busy_backoff_duration(attempt, 40, 250)
                    } else {
                        std::time::Duration::from_millis(50)
                    };
                    std::thread::sleep(delay);
                } else {
                    break;
                }
            }
        }
    }
    let err = last_err.expect("MAX_ATTEMPTS >= 1");
    emit_runner_jsonl(json!({
        "event": "invocation_cleanup_failed",
        "invocation": call_id,
        "target_state": target_state,
        "attempts": attempts,
        "error": sanitize_user_facing_error(&err.to_string()),
    }));
    Err(err)
}

async fn retry_invocation_cleanup_async(
    store: &mut Store,
    call_id: &str,
    target_state: &'static str,
    sql: &str,
) -> Result<()> {
    const MAX_ATTEMPTS: usize = 8;
    let mut last_err = None;
    let mut attempts = 0;
    for attempt in 1..=MAX_ATTEMPTS {
        attempts = attempt;
        match store.transaction(|db| {
            db.execute(sql, params![call_id, now()])?;
            Ok(())
        }) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let busy = is_transient_sqlite_busy(&err);
                let should_retry = attempt < MAX_ATTEMPTS && (busy || attempt < 3);
                last_err = Some(err);
                if should_retry {
                    let delay = if busy {
                        sqlite_busy_backoff_duration(attempt, 40, 250)
                    } else {
                        std::time::Duration::from_millis(50)
                    };
                    tokio::time::sleep(delay).await;
                } else {
                    break;
                }
            }
        }
    }
    let err = last_err.expect("MAX_ATTEMPTS >= 1");
    emit_runner_jsonl(json!({
        "event": "invocation_cleanup_failed",
        "invocation": call_id,
        "target_state": target_state,
        "attempts": attempts,
        "error": sanitize_user_facing_error(&err.to_string()),
    }));
    Err(err)
}

async fn abandon_prepared_invocation_async(store: &mut Store, call_id: &str) -> Result<()> {
    retry_invocation_cleanup_async(
        store,
        call_id,
        "abandoned_preparation",
        "UPDATE invocations SET state='abandoned_preparation', updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
    )
    .await
}

async fn interrupt_dispatched_invocation_async(store: &mut Store, call_id: &str) -> Result<()> {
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
    store: &mut Store,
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
    super::live::remove(root, call_id);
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

async fn cancel_responded_invocation_async(store: &mut Store, call_id: &str) -> Result<()> {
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
) -> Result<Vec<String>> {
    let calls = cleanup_worker_invocations_tx(db, work, actor, true)?;
    reconcile_dispatched_outbox(db, Some(work), Some(actor), true)?;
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
    store: &mut Store,
    root: &Path,
    work: &str,
    actor: &str,
) -> Result<Vec<String>> {
    if !has_worker_leftovers(store, work, actor)? {
        return Ok(Vec::new());
    }
    let cleaned_calls = retry_busy_transaction_async(store, |db| {
        cleanup_worker_leftovers_tx(db, work, actor)
    })
    .await?;
    for call in &cleaned_calls {
        super::live::remove(root, call);
    }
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

struct DecisionFreshnessAnchor {
    work_reference: Option<String>,
    persona_revision: i64,
    participation_revision: i64,
    control_versions: Value,
}

impl DecisionFreshnessAnchor {
    fn from_snapshot(snapshot: &Snapshot) -> Self {
        Self {
            work_reference: snapshot_work_reference(&snapshot.data).map(str::to_owned),
            persona_revision: snapshot.persona_revision,
            participation_revision: snapshot.participation_revision,
            control_versions: snapshot.data["control_versions"].clone(),
        }
    }
}

fn check_decision_anchor_stale(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    anchor: &DecisionFreshnessAnchor,
) -> Result<bool> {
    if let Some(expected_work_ref) = anchor.work_reference.as_deref() {
        let cur_work_rev: Option<i64> = db
            .query_row(
                "SELECT revision FROM heads WHERE kind='work' AND id=?1",
                [work],
                |r| r.get(0),
            )
            .optional()?;
        let Some(rev) = cur_work_rev else {
            return Ok(true);
        };
        if format!("work:{work}@{rev}") != expected_work_ref {
            return Ok(true);
        }
    }
    let cur_persona_rev: Option<i64> = db
        .query_row(
            "SELECT revision FROM heads WHERE kind='persona' AND id=?1",
            [actor],
            |r| r.get(0),
        )
        .optional()?;
    if cur_persona_rev != Some(anchor.persona_revision) {
        return Ok(true);
    }
    let part_id = format!("{work}/{actor}");
    let cur_part_rev: Option<i64> = db
        .query_row(
            "SELECT revision FROM heads WHERE kind='participation' AND id=?1",
            [&part_id],
            |r| r.get(0),
        )
        .optional()?;
    if cur_part_rev != Some(anchor.participation_revision) {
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

pub async fn invoke(
    root: &Path,
    work: &str,
    actor: &str,
    settings: provider::DirectSettings,
    request: provider::ProviderRequest,
    probe: bool,
) -> Result<provider::ProviderOutput> {
    let (output, _) = invoke_inner(root, work, actor, settings, request, probe, false).await?;
    Ok(output)
}

async fn invoke_inner(
    root: &Path,
    work: &str,
    actor: &str,
    settings: provider::DirectSettings,
    request: provider::ProviderRequest,
    probe: bool,
    defer_benchmark: bool,
) -> Result<(provider::ProviderOutput, Option<MeasuredSpeedSample>)> {
    let mut store = Store::open(root)?;
    let cfg = config(&store)?;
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
    let is_background_assessment = probe;
    // Acquire the local LLM dispatch semaphore & lifecycle read lock BEFORE
    // starting/switching llama-server so concurrent personas can never kill an
    // active stream mid-flight.
    let mut local_llm_guard = if is_local_llm {
        match acquire_local_llm_guard(root, work, actor, Some(&call_id), &cfg, &settings, prompt_bytes, is_background_assessment).await {
            Ok(guard) => Some(guard),
            Err(err) => {
                let _ = abandon_prepared_invocation_async(&mut store, &call_id).await;
                return Err(err);
            }
        }
    } else {
        None
    };
    let mut colab_guard = if is_colab_cli {
        match acquire_colab_cli_guard(root, work, actor, Some(&call_id), &cfg, &settings, prompt_bytes, is_background_assessment).await {
            Ok(guard) => Some(guard),
            Err(setup_err) => {
                let clean_error = sanitize_user_facing_error_for_db(&store.db, &setup_err.raw_error);
                if crate::process_control::signal().is_some()
                    || store::stopped(&store.db, work, actor)?.is_some()
                    || is_colab_setup_cancelled(&setup_err.raw_error)
                {
                    let _ = abandon_prepared_invocation_async(&mut store, &call_id).await;
                    return Err(failure(clean_error));
                }
                match schedule_colab_pre_dispatch_recovery(
                    &mut store,
                    work,
                    actor,
                    &call_id,
                    &setup_err.raw_error,
                    &clean_error,
                    setup_err.cooldown_remaining,
                    probe,
                )? {
                    ColabRecoveryOutcome::Scheduled => {
                        return Err(failure(clean_error));
                    }
                    ColabRecoveryOutcome::Exhausted => {
                        let _ = abandon_prepared_invocation_async(&mut store, &call_id).await;
                        return Err(failure(format!(
                            "Google Colab bridge setup failed after {MAX_COLAB_PRE_DISPATCH_RETRIES} automatic recovery attempts: {clean_error}"
                        )));
                    }
                    ColabRecoveryOutcome::NotEligible => {
                        let _ = abandon_prepared_invocation_async(&mut store, &call_id).await;
                        return Err(failure(clean_error));
                    }
                }
            }
        }
    } else {
        None
    };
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
            let _ = abandon_prepared_invocation_async(&mut store, &call_id).await;
            return Err(err);
        }
        Ok(Err(err)) => {
            let _ = abandon_prepared_invocation_async(&mut store, &call_id).await;
            return Err(err.into());
        }
        Err(_) => {
            let _ = abandon_prepared_invocation_async(&mut store, &call_id).await;
            return Err(failure("provider credential/request preparation timed out"));
        }
    };
    let audit = prepared.audit().clone();
    enum PreDispatchOutcome {
        Dispatched,
        Stopped,
        Stale,
    }
    let mut cached_snapshot: Option<Snapshot> = None;
    let pre_dispatch = match retry_busy_transaction_async(&mut store, |db| {
        if store::stopped(db, work, actor)?.is_some() || crate::process_control::signal().is_some()
        {
            db.execute(
                "UPDATE invocations SET state='abandoned_preparation',updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
                params![call_id, now()],
            )?;
            return Ok(PreDispatchOutcome::Stopped);
        }
        if probe {
            let object: String = db.query_row(
                "SELECT snapshot FROM invocations WHERE id=?1",
                [&call_id],
                |r| r.get(0),
            )?;
            let prepared: Value = store::object(db, &object)?;
            let original = prepared["source_invocation"]
                .as_str()
                .ok_or_else(|| failure("Comparison lacks its authorizing decision"))?;
            assessment_authority(db, &source_snapshot(db, original)?)?;
        } else {
            let current = store::required(db, "work", work)?;
            if current.body["last_dissolution"].is_string() {
                let source = match cached_snapshot.as_ref() {
                    Some(snap) => snap,
                    None => {
                        cached_snapshot = Some(source_snapshot(db, &call_id)?);
                        cached_snapshot.as_ref().expect("cached_snapshot just set")
                    }
                };
                let prior = snapshot_work_reference(&source.data)
                    .ok_or_else(|| failure("Missing prepared activity revision"))?;
                if store::exact(db, prior)?.body["last_dissolution"]
                    != current.body["last_dissolution"]
                {
                    return Err(failure("The activity ended after this decision was prepared"));
                }
            } else if cached_snapshot.is_none() {
                cached_snapshot = source_snapshot(db, &call_id).ok();
            }
            if let Some(snap) = cached_snapshot.as_ref() {
                let anchor = DecisionFreshnessAnchor::from_snapshot(snap);
                if check_decision_anchor_stale(db, work, actor, &anchor)? {
                    db.execute(
                        "UPDATE invocations SET state='abandoned_preparation',updated=?2 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
                        params![call_id, now()],
                    )?;
                    return Ok(PreDispatchOutcome::Stale);
                }
            }
        }
        let digest = store::put(db, &audit)?;
        let changed = db.execute(
            "UPDATE invocations SET state=?2,receipt=?3,updated=?4 WHERE id=?1 AND state IN ('prepared','probe_prepared')",
            params![
                call_id,
                if probe { "probe_dispatched" } else { "dispatched" },
                digest,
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
            let _ = abandon_prepared_invocation_async(&mut store, &call_id).await;
            return Err(err);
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
    let decision_anchor = cached_snapshot
        .as_ref()
        .map(DecisionFreshnessAnchor::from_snapshot);
    // Only ordinary active-character decisions can have a public draft. A
    // missing or unreadable observation must not prevent provider dispatch.
    let ordinary = !probe
        && cached_snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.invocation == call_id
                && snapshot.actor == actor
                && snapshot.work == work
                && snapshot.model.is_some()
                && !super::tray::has_context_recovery(&snapshot.data)
        });
    let cancellation = if ordinary {
        provider::Cancellation::with_public_reply(&call_id)
    } else {
        provider::Cancellation::default()
    };
    let mut progress = super::live::Publisher::new(root, &call_id);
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
    tokio::pin!(pending);
    let response = loop {
        tokio::select! {
            value=&mut pending=>break value.and_then(|value|value.bound_to(&audit,&intent)),
            _=tokio::time::sleep(std::time::Duration::from_millis(100))=>{
                if crate::process_control::signal().is_some() {
                    cancellation.cancel();
                } else {
                    let cur_dv: Option<i64> = store
                        .db
                        .query_row("PRAGMA data_version", [], |r| r.get(0))
                        .ok();
                    if cur_dv.is_none() || cur_dv != last_control_data_version {
                        match poll_control_stopped(&store.db, work, actor) {
                            ControlPoll::Stopped => cancellation.cancel(),
                            ControlPoll::Running => {
                                if let Some(anchor) = decision_anchor.as_ref() {
                                    match check_decision_anchor_stale(&store.db, work, actor, anchor) {
                                        Ok(true) => {
                                            stale_during_stream = true;
                                            cancellation.cancel();
                                        }
                                        Ok(false) => last_control_data_version = cur_dv,
                                        Err(ref err) if is_transient_sqlite_busy(err) => {}
                                        Err(_) => {}
                                    }
                                } else {
                                    last_control_data_version = cur_dv;
                                }
                            }
                            ControlPoll::Busy => {}
                        }
                    }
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
    drop(progress);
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
                        let _ = interrupt_dispatched_invocation_async(&mut store, &call_id).await;
                        return Err(prep_err);
                    }
                    Err(join_err) => {
                        let _ = interrupt_dispatched_invocation_async(&mut store, &call_id).await;
                        return Err(failure(format!(
                            "provider evidence preparation failed: {join_err}"
                        )));
                    }
                }
            } else {
                match prepare_attempt_evidence(&output.attempt) {
                    Ok(prepared) => prepared,
                    Err(prep_err) => {
                        let _ = interrupt_dispatched_invocation_async(&mut store, &call_id).await;
                        return Err(prep_err);
                    }
                }
            };
            let terminal = match retry_busy_transaction_async(&mut store, |db| {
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
                        || decision_anchor
                            .as_ref()
                            .map(|anchor| check_decision_anchor_stale(db, work, actor, anchor))
                            .transpose()?
                            .unwrap_or(false));
                let stopped = output.disposition != provider::CompletionDisposition::Ready
                    || stale
                    || store::stopped(db, work, actor)?.is_some()
                    || crate::process_control::signal().is_some();
                let mut state = match (probe, stopped) {
                    (true, false) => "probe_complete",
                    (true, true) => "probe_canceled",
                    (false, true) => "canceled_response",
                    (false, false) => "responded",
                };
                if !probe {
                    match super::character::verified_supply(db, &call_id, &receipt, response) {
                        Ok(Some(body)) => { store::write(db,"character_use",&call_id,0,&body,Some(&call_id))?; }
                        Ok(None) => {}
                        Err(error) => {
                            state="unverified_response";
                            store::event(db,work,"runtime",actor,"character_input_unverified",
                                &json!({"invocation":call_id,"receipt":format!("object:{receipt}"),"response":format!("object:{response}"),"reason":sanitize_user_facing_error_for_db(db,&error.to_string())}),Some(&call_id))?;
                        }
                    }
                }
                let snapshot:String=db.query_row("SELECT snapshot FROM invocations WHERE id=?1",[&call_id],|r|r.get(0))?;
                store::write(db,"provider_completion",&call_id,0,&json!({"invocation":call_id,"work":work,"actor":actor,
                    "snapshot":format!("object:{snapshot}"),"response":format!("object:{response}"),"receipt":format!("object:{receipt}"),
                    "disposition":state,"model":output.reported_model,"prompt_sha256":output.attempt.audit.prompt_sha256,
                    "wire_sha256":output.attempt.audit.request_sha256}),Some(&call_id))?;
                let changed = db.execute(
                    "UPDATE invocations SET state=?2,response=?3,receipt=?4,updated=?5 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                    params![
                        call_id,
                        state,
                        response,
                        receipt,
                        now()
                    ],
                )?;
                if changed != 1 {
                    return Err(failure("provider completion no longer owned"));
                }
                Ok(state)
            })
            .await
            {
                Ok(state) => state,
                Err(db_err) => {
                    let _ = interrupt_dispatched_invocation_async(&mut store, &call_id).await;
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
            let clean_error = sanitize_user_facing_error_for_db(&store.db, &error.to_string());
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
                                    interrupt_dispatched_invocation_async(&mut store, &call_id)
                                        .await;
                                return Err(prep_err);
                            }
                        }
                    }
                    _ => None,
                }
            };
            let was_cancelled = match retry_busy_transaction_async(&mut store, |db| {
                let stale = !probe
                    && (stale_during_stream
                        || decision_anchor
                            .as_ref()
                            .map(|anchor| check_decision_anchor_stale(db, work, actor, anchor))
                            .transpose()?
                            .unwrap_or(false));
                let cancelled = error_is_cancelled
                    || stale
                    || crate::process_control::signal().is_some()
                    || store::stopped(db, work, actor)?.is_some();
                if cancelled {
                    // Keep the original dispatch RequestAudit digest in `receipt` so
                    // accounting and usage verifiers accept `('interrupted', NULL)` cleanly.
                    db.execute(
                        "UPDATE invocations SET state='interrupted',updated=?2 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                        params![call_id, now()],
                    )?;
                    return Ok(true);
                }
                let receipt = match (&error, prepared_err_evidence.as_ref()) {
                    (provider::ProviderError::Attempt { receipt, .. }, Some(prepared)) => {
                        store_prepared_attempt_evidence(db, receipt, prepared)?
                    }
                    _ => store::put(
                        db,
                        &json!({"error":clean_error,"dispatch_observation":"consult prepared receipt; no automatic retry"}),
                    )?,
                };
                let changed = db.execute(
                    "UPDATE invocations SET state='provider_failed',receipt=?2,updated=?3 WHERE id=?1 AND state IN ('dispatched','probe_dispatched')",
                    params![call_id, receipt, now()],
                )?;
                if changed != 1 {
                    return Ok(false);
                }
                let fresh_inference_scheduled = recovery::schedule(
                    db,
                    work,
                    actor,
                    &call_id,
                    &format!("object:{receipt}"),
                    &error,
                    probe,
                )?;
                store::event(
                    db,
                    work,
                    "runtime",
                    actor,
                    "provider_failure",
                    &json!({"invocation":call_id,"error":clean_error,"receipt":format!("object:{receipt}"),"automatic_retry":fresh_inference_scheduled,"fresh_inference_scheduled":fresh_inference_scheduled}),
                    Some(&call_id),
                )?;
                Ok(false)
            })
            .await
            {
                Ok(cancelled) => cancelled,
                Err(db_err) => {
                    let _ = interrupt_dispatched_invocation_async(&mut store, &call_id).await;
                    return Err(db_err);
                }
            };
            if was_cancelled && !error_is_cancelled {
                return Err(Box::new(InvocationCanceled(clean_error)));
            }
            Err(error.into())
        }
    }
}

const REJECTION_BACKOFF_SECONDS: &[i64] = &[0, 2, 5, 15, 30];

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
) -> Result<bool> {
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
        return Ok(false);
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
    let delay_seconds = REJECTION_BACKOFF_SECONDS
        [(consecutive_rejections - 1).min(REJECTION_BACKOFF_SECONDS.len() - 1)];
    let not_before_unix = (delay_seconds > 0).then(|| rejected_at.saturating_add(delay_seconds));

    let safe_error = sanitize_user_facing_error_for_db(db, error);
    store::event(
        db,
        &snapshot.work,
        "runtime",
        &snapshot.actor,
        "decision_rejected",
        &json!({
            "invocation": snapshot.invocation,
            "reason": safe_error,
            "rejected_response": response.map(|r| format!("object:{r}")),
            "effects_adopted": false,
            "consecutive_rejections": consecutive_rejections,
            "same_reason_streak": same_reason_streak,
            "delay_seconds": delay_seconds,
            "not_before_unix": not_before_unix,
        }),
        Some(&snapshot.invocation),
    )?;
    Ok(true)
}

fn reject(store: &mut Store, snapshot: &Snapshot, error: &str) -> Result<bool> {
    retry_busy_transaction(store, |db| reject_tx(db, snapshot, error))
}

async fn reject_async(store: &mut Store, snapshot: &Snapshot, error: &str) -> Result<bool> {
    retry_busy_transaction_async(store, |db| reject_tx(db, snapshot, error)).await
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
            Continuation::Wait { .. } => {
                let effective_wake = super::peer_wait::effective_wake_at_unix(db, &part)?;
                effective_wake.is_some_and(|t| t <= current_unix)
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

async fn decision(root: &Path, work: &str, actor: &str, session: Option<&str>) -> Result<()> {
    let mut store = Store::open(root)?;
    let Some(snapshot) = retry_busy_store_async(&mut store, |store| {
        context::prepare_when(store, work, actor, |db| {
            Ok(crate::process_control::signal().is_none()
                && !admission_paused(db)?
                && !super::live::finish_requested(db, session)?
                && store::stopped(db, work, actor)?.is_none()
                && continuation_admissible(db, work, actor)?)
        })
    })
    .await?
    else {
        return Ok(());
    };
    let persona = source_persona(&store.db, &snapshot)?;
    let request = context::request_for_mode(&store.db, &snapshot, Some(persona.provider.mode))?;
    emit_runner_jsonl(json!({"event":"decision_prepared","actor":actor,"work":work,"invocation":snapshot.invocation,"model":persona.provider.model,"effort":persona.provider.effort,"character_model":persona.model,"prompt_bytes":request.prompt.len()}));
    let (output, speed_sample) =
        match invoke_inner(root, work, actor, persona.provider, request, false, true).await {
            Ok(pair) => pair,
            Err(error) => {
                if crate::process_control::signal().is_some()
                    || store::stopped(&store.db, work, actor)?.is_some()
                    || boxed_error_is_provider_cancelled(&error)
                    || error.downcast_ref::<InvocationCanceled>().is_some()
                {
                    cleanup_stopped_invocation_async(&mut store, root, &snapshot.invocation)
                        .await?;
                    return Ok(());
                }
                if let Some(recovery) = recovery::scheduled(&store.db, &snapshot.invocation)? {
                    emit_runner_jsonl(json!({"event":"inference_recovery_scheduled","work":work,"actor":actor,"invocation":snapshot.invocation,"recovery":recovery}));
                    return Ok(());
                }
                if let Some(recovery) = context::pending_context_recovery(&store.db, work, actor)? {
                    if recovery["failed_invocation"] == snapshot.invocation {
                        let event = if is_output_recovery_cause(recovery["cause"].as_str()) {
                            "output_recovery_scheduled"
                        } else {
                            "context_recovery_scheduled"
                        };
                        retry_busy_transaction_async(&mut store, |db| {
                            store::event(
                                db,
                                work,
                                "runtime",
                                actor,
                                event,
                                &recovery,
                                Some(&snapshot.invocation),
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
                        return Ok(());
                    }
                }
                return Err(error);
            }
        };
    let accepted =
        retry_busy_store_async(&mut store, |store| operations::adopt(store, &snapshot.invocation))
            .await;
    if let Some(sample) = speed_sample {
        record_measured_speed_fire_and_forget(sample);
    }
    match accepted {
        Ok(value) => {
            notify_workspace_wakeup(root);
            emit_runner_jsonl(json!({"event":"decision_accepted","actor":actor,"invocation":snapshot.invocation,"work_status":value.work.status,"continuation":value.continuation,"operations":value.operations.iter().map(|o|&o.tool).collect::<Vec<_>>(),"usage":output.usage}));
        }
        Err(error) if is_transient_sqlite_busy(&error) => {
            return Err(error);
        }
        Err(error) => {
            if crate::process_control::signal().is_some()
                || store::stopped(&store.db, work, actor)?.is_some()
                || snapshot_is_stale(&store.db, &snapshot)?
            {
                cancel_responded_invocation_async(&mut store, &snapshot.invocation).await?;
                return Ok(());
            }
            if reject_async(&mut store, &snapshot, &error.to_string()).await? {
                emit_runner_jsonl(json!({"event":"decision_rejected","work":work,"actor":actor,"invocation":snapshot.invocation,"reason":sanitize_user_facing_error_for_db(&store.db,&error.to_string())}));
            }
        }
    }
    Ok(())
}

async fn adopt_orphaned_responded(
    root: &Path,
    work: &str,
    actor: &str,
    call_id: &str,
    snapshot_digest: &str,
) -> Result<()> {
    let mut store = Store::open(root)?;
    super::live::remove(root, call_id);
    let accepted =
        retry_busy_store_async(&mut store, |store| operations::adopt(store, call_id)).await;
    match accepted {
        Ok(value) => {
            notify_workspace_wakeup(root);
            emit_runner_jsonl(json!({
                "event": "decision_accepted",
                "actor": actor,
                "invocation": call_id,
                "work_status": value.work.status,
                "continuation": value.continuation,
                "operations": value.operations.iter().map(|o| &o.tool).collect::<Vec<_>>(),
                "recovered_orphan_responded": true,
            }));
        }
        Err(error) if is_transient_sqlite_busy(&error) => {
            return Err(error);
        }
        Err(error) => {
            let snapshot: Snapshot = store::object(&store.db, snapshot_digest)?;
            if crate::process_control::signal().is_some()
                || store::stopped(&store.db, work, actor)?.is_some()
                || snapshot_is_stale(&store.db, &snapshot)?
            {
                cancel_responded_invocation_async(&mut store, call_id).await?;
                return Ok(());
            }
            if reject_async(&mut store, &snapshot, &error.to_string()).await? {
                emit_runner_jsonl(json!({
                    "event": "decision_rejected",
                    "work": work,
                    "actor": actor,
                    "invocation": call_id,
                    "reason": sanitize_user_facing_error_for_db(&store.db, &error.to_string()),
                }));
            }
        }
    }
    Ok(())
}

fn assessment_authority(db: &rusqlite::Connection, source: &Snapshot) -> Result<()> {
    let persona = store::required(db, "persona", &source.actor)?;
    let work = store::required(db, "work", &source.work)?;
    let work_changed =
        snapshot_work_reference(&source.data) != Some(work.reference.handle().as_str());
    if persona.reference.revision != source.persona_revision || work_changed {
        return Err(failure(
            "The activity or character configuration changed during this comparison",
        ));
    }
    if store::stopped(db, &source.work, &source.actor)?.is_some()
        || crate::process_control::signal().is_some()
    {
        return Err(failure("The comparison was stopped"));
    }
    Ok(())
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
    let mut store = Store::open(root)?;
    let source = super::assessment::dispatch_source(&store.db, actor, work, invocation, op)?;
    let input: tools::AssessModel = serde_json::from_value(op.input.clone())?;
    let operation = &op.id;
    let persona = source_persona(&store.db, &source)?;
    let subject = super::assessment::Subject::resolve(&store.db, &persona, &input, source.development_version)?;
    let old = context::model(&store.db, &persona)?;
    let new = subject.candidate().map(|record| {
        let digest = record.body["model"].as_str().ok_or_else(|| failure("Candidate missing model"))?;
        store::object::<ModelPackage>(&store.db, digest)
    }).transpose()?;
    let kind = subject.kind();
    let contract = FeatureContract::standard();
    let control_params = super::assessment::control::matched_control_params(&persona)?;
    let assessment_id = super::id("assessment")?;
    let cases = input
        .probes
        .iter()
        .map(|probe| subject.prepare(&store.db, &persona, probe))
        .collect::<Result<Vec<_>>>()?;
    let schema = super::assessment::schema();
    let schema_digest = store::put(&store.db, &schema)?;
    let mut observations = Vec::new();
    let mut interrupted = None;
    struct PreparedArmMeta {
        call: String,
        expected_prompt: String,
        snapshot_body: Value,
        arm: Value,
    }
    for (case_index, (probe, case)) in input.probes.iter().zip(cases).enumerate() {
        let images = context::retained_images(&store.db, &case.images)?;
        let image_audit: Vec<_> = images.iter().map(provider::ImageInput::audit).collect();
        let fixed = json!({"situation":case.scenario,"resources":case.resources,"output_meanings":contract.outputs});
        let matched = store::put(
            &store.db,
            &json!({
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
                "seed": control_params["seed"],
                "configuration_sha256": control_params["configuration_sha256"],
            }),
        )?;
        let conditions = subject.arms(probe.include_no_character)?;
        let (assignments, unblinding) = super::assessment::control::blind_arm_presentation(
            &assessment_id,
            case_index,
            conditions,
        );
        let mut arms = Vec::new();
        if let Err(error) = assessment_authority(&store.db, &source) {
            interrupted = Some(sanitize_user_facing_error_for_db(
                &store.db,
                &error.to_string(),
            ));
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
            };
            let mut arm = json!({
                "blind_label": blind_label,
                "arm": name,
                "model": model,
                "evaluation": numbers.evaluation,
                "invocation": call,
            });
            if let Some(values) = numbers.option_inclinations {
                arm["option_inclinations"] = values;
            }
            prepared_metas.push(PreparedArmMeta {
                call,
                expected_prompt,
                snapshot_body,
                arm,
            });
            arm_requests.push(request);
        }
        retry_busy_transaction_async(&mut store, |db| {
            let ts = now();
            for meta in &prepared_metas {
                let snapshot = store::put(db, &meta.snapshot_body)?;
                db.execute(
                    "INSERT INTO invocations VALUES(?1,?2,?3,'probe_prepared',?4,NULL,NULL,?5,?5)",
                    params![meta.call, work, actor, snapshot, ts],
                )?;
            }
            Ok(())
        })
        .await?;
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
        retry_busy_transaction_async(&mut store, |db| {
            let ts = now();
            for (call, arm, error) in &mut arm_results {
                if let Some(reason) = error.as_deref() {
                    let safe_reason = sanitize_user_facing_error_for_db(db, reason);
                    db.execute("UPDATE invocations SET state=CASE state WHEN 'probe_complete' THEN 'probe_invalid'
                        WHEN 'probe_prepared' THEN 'abandoned_preparation'
                        WHEN 'probe_dispatched' THEN 'uncertain' ELSE state END, updated=?2 WHERE id=?1",
                        params![call.as_str(), ts])?;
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
            Ok(())
        })
        .await?;
        for (call, arm, error) in arm_results {
            if error.is_some() {
                super::live::remove(root, &call);
                if interrupted.is_none() {
                    interrupted = error;
                }
            }
            arms.push(arm);
        }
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
    retry_busy_transaction_async(&mut store, |db| {
        let final_interrupted = interrupted.clone().or_else(|| {
            assessment_authority(db, &source)
                .err()
                .map(|e| sanitize_user_facing_error_for_db(db, &e.to_string()))
        });
        let completed=final_interrupted.is_none() && observations.len()==input.probes.len();
        let body=json!({"owner":actor,"candidate":input.candidate,"predecessor":persona.model,"completed":completed,
            "format":"matched-behavior-v3","source_operation":operation,"comparison_kind":kind,"active_model":persona.model,
            "interruption":final_interrupted,"observations":observations,
            "meaning":"Isolated hypothetical choices under matched inputs. A live outcome and its interpretation require their own evidence."});
        let r=store::write(db,"assessment",&assessment_id,0,&body,Some(invocation))?;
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
    let mut store = Store::open(root)?;
    let cfg = config(&store)?;
    match op.tool.as_str() {
        "command.install" => {
            let input=serde_json::from_value(op.input.clone())?;
            super::commands::install(root,actor,Some(invocation),&input,None,move ||control_observation(&store,work,actor).is_some()).await
        }
        "command.run" => {
            let input=serde_json::from_value(op.input.clone())?;
            let origin=super::commands::Origin{actor,work:Some(work),invocation:Some(invocation),operation:Some(&op.id)};
            super::commands::run(root,origin,&input,move ||control_observation(&store,work,actor).is_some()).await
        }
        "command.local" => {
            let input: super::commands::local::Run = serde_json::from_value(op.input.clone())?;
            let directory = if input.effective_directory() == super::commands::local::Directory::Workspace {
                let source = source_snapshot(&store.db, invocation)?;
                PathBuf::from(source.data["host_working_directory"].as_str()
                    .ok_or_else(|| failure("The admitted decision did not name a shared working directory"))?)
            } else { cfg.working_directory };
            let (root, work, actor, call, operation) = (root.to_owned(), work.to_owned(), actor.to_owned(), invocation.to_owned(), op.id.clone());
            tokio::task::spawn_blocking(move || {
                let origin = super::commands::Origin {actor:&actor, work:Some(&work), invocation:Some(&call), operation:Some(&operation)};
                super::commands::local::run(&root, &directory, origin, input, || control_observation(&store, &work, &actor).is_some())
            }).await?
        }
        "geometry.install" => {
            let input = serde_json::from_value(op.input.clone())?;
            super::geometry::install(root,actor,Some(invocation),&input,move ||control_observation(&store,work,actor).is_some()).await
        }
        "geometry.render" => {
            let input = serde_json::from_value(op.input.clone())?;
            match super::geometry::render_for(root, Some(actor), &input, move || control_observation(&store, work, actor).is_some()).await {
                Ok(result)=>Ok(result),
                Err(error)=>Ok(json!({"success":false,"source":input.reference,"companions":input.companions,"parameters":input.parameters,"error":sanitize_user_facing_error(&error.to_string())})),
            }
        }
        "geometry.profile_stl" => {
            let input=serde_json::from_value(op.input.clone())?;
            super::geometry::profile::run(root,input,actor,Some(work),Some(invocation)).await
        }
        "geometry.inspect_stl" => {
            let input:super::geometry::Inspect=serde_json::from_value(op.input.clone())?;
            super::geometry::inspect_for(root, Some(actor), input).await
        }
        "workspace.list" => {
            let page: tools::ListDirectory = serde_json::from_value(op.input.clone())?;
            let source = source_snapshot(&store.db, invocation)?;
            let directory = source.data["host_working_directory"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or(cfg.working_directory);
            tokio::task::spawn_blocking(move || {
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
            let source = source_snapshot(&store.db, invocation)?;
            let directory = source.data["host_working_directory"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or(cfg.working_directory);
            tokio::task::spawn_blocking(move || {
                super::workspace::write_file(
                    &store.db,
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
            let source = source_snapshot(&store.db, invocation)?;
            let directory = source.data["host_working_directory"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or(cfg.working_directory);
            tokio::task::spawn_blocking(move || {
                super::workspace::edit_file(
                    &store.db,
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
            let source = source_snapshot(&store.db, invocation)?;
            let directory = source.data["host_working_directory"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or(cfg.working_directory);
            tokio::task::spawn_blocking(move || {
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
            let source = source_snapshot(&store.db, invocation)?;
            let directory = PathBuf::from(
                source.data["host_working_directory"]
                    .as_str()
                    .ok_or_else(|| {
                        failure("The admitted decision did not name a shared working directory")
                    })?,
            );
            let input: super::workspace::open::Open = serde_json::from_value(op.input.clone())?;
            let (work, actor, call, operation) = (
                work.to_owned(),
                actor.to_owned(),
                invocation.to_owned(),
                op.id.clone(),
            );
            tokio::task::spawn_blocking(move || {
                super::workspace::open::capture(
                    &mut store,
                    &directory,
                    &work,
                    &actor,
                    &call,
                    &operation,
                    input,
                )
            })
            .await?
        }
        "compute.inspect" => {
            let input: tools::InspectProgram = serde_json::from_value(op.input.clone())?;
            let program = super::workspace::program(&store.db,&input.program)?;
            let format=program.format();
            let size=program.bytes.len();
            let interface=tokio::task::spawn_blocking(move || crate::computation::module_interface(&program.bytes)).await?.map_err(failure)?;
            Ok(json!({"program":input.program,"source":program.source,"format":format,"bytes":size,
                "engine":crate::computation::engine_revision(),"imports":interface.imports,"exports":interface.exports,
                "declares_compute_interface":interface.compute_exports && interface.imports.is_empty(),"executed":false}))
        }
        "compute.run" => {
            let input: tools::Compute = serde_json::from_value(op.input.clone())?;
            let program = super::workspace::program(&store.db, &input.program)?;
            let evidence=json!({"format":program.format(),"source":program.source,"bytes":program.bytes.len(),
                "profile":crate::computation::PROFILE,"arch":std::env::consts::ARCH,"os":std::env::consts::OS,
                "input_sha256":crate::store::sha256_bytes(input.input.as_bytes()),"input_bytes":input.input.len()});
            let outcome = super::workspace::compute(program, input.input, move || {
                control_observation(&store, work, actor).is_some()
            }).await?;
            Ok(json!({"program":input.program,"engine":crate::computation::engine_revision(),"execution":evidence,"outcome":outcome}))
        }
        "asset.import" => {
            let input: tools::Import = serde_json::from_value(op.input.clone())?;
            let source = source_snapshot(&store.db, invocation)?;
            let directory = source.data["host_working_directory"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or(cfg.working_directory);
            let (actor, call, operation) =
                (actor.to_owned(), invocation.to_owned(), op.id.clone());
            tokio::task::spawn_blocking(move || {
                let (path, bytes) = super::workspace::read_file(&directory, &input.host_path)?;
                let live_secrets =
                    crate::secret_hygiene::collect_live_secrets_for_db(&store.db, &[]);
                let scan =
                    crate::secret_hygiene::scan_bytes(&input.host_path, &bytes, &live_secrets);
                if !scan.is_clean() {
                    return Err(failure(scan.format_block_error(
                        "asset.import",
                        "Remove or redact credentials from the host file before importing into the shared asset vault.",
                    )));
                }
                retry_busy_transaction(&mut store, |db| {
                    let blob = store::put_bytes(db, "application/octet-stream", &bytes)?;
                    db.execute_batch("SAVEPOINT import_metadata")?;
                    let saved = operations::save_asset(
                        db,
                        &actor,
                        &call,
                        &operation,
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
            })
            .await?
        }
        "image.render_svg" => {
            let x: tools::RenderSvg = serde_json::from_value(op.input.clone())?;
            let asset = store::exact(&store.db, &x.reference)?;
            let source = asset.body["blob"].as_str().ok_or_else(||failure("Missing SVG source bytes"))?;
            let bytes = store::bytes(&store.db, source)?;
            let (png, width, height, omitted, source_width, source_height, scale, downscaled) = tokio::task::spawn_blocking(move || -> Result<_> {
                let image = crate::vector_preview::render(&bytes, 1.0, None).map_err(failure)?;
                Ok((
                    image.pixels.encode_png()?,
                    image.pixels.width(),
                    image.pixels.height(),
                    image.omitted_external_images,
                    image.source_width,
                    image.source_height,
                    image.scale,
                    image.downscaled,
                ))
            }).await??;
            let blob = retry_busy_transaction_async(&mut store, |db| {
                store::put_bytes(db, "image/png", &png)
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
                "bytes": png.len(),
            }))
        }
        "image.read" => {
            let input: tools::ImageRead = serde_json::from_value(op.input.clone())?;
            let source = source_snapshot(&store.db, invocation)?;
            let directory = source.data["host_working_directory"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or(cfg.working_directory);
            tokio::task::spawn_blocking(move || {
                let (path, bytes) = super::workspace::read_file(&directory, &input.path)?;
                let mime = context::image_media(&bytes).ok_or_else(|| {
                    failure("unsupported image bytes: PNG, JPEG, GIF or WebP required")
                })?;
                let blob = retry_busy_transaction(&mut store, |db| {
                    store::put_bytes(db, mime, &bytes)
                })?;
                Ok(
                    json!({"path":path,"reference":format!("object:{blob}"),"image_blob":blob,"mime":mime,"bytes":bytes.len(),"next_context":"Exact captured bytes are supplied as image input. Select reference in next_context.references to keep this image in later decisions without recapturing its host file."}),
                )
            })
            .await?
        }
        "persona.assess" => assess(root, work, actor, invocation, op).await,
        _ => Err(failure("unrecognized external effect")),
    }
}

async fn bundle_project(root: &Path, work: &str, actor: &str, call: &str, input: Value) -> Result<(Value, Option<ReturnedFile>)> {
    let store = Store::open(root)?;
    let source = source_snapshot(&store.db, call)?;
    let directory = PathBuf::from(source.data["host_working_directory"].as_str()
        .ok_or_else(|| failure("The admitted decision did not name a shared working directory"))?);
    let selection = serde_json::from_value(input)?;
    let (work, actor) = (work.to_owned(), actor.to_owned());
    let capture = tokio::task::spawn_blocking(move || {
        let mut polled = None::<std::time::Instant>;
        super::workspace::bundle::capture(&directory, selection, || {
            if polled.is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(100)) { return false; }
            polled = Some(std::time::Instant::now());
            control_observation(&store, &work, &actor).is_some()
        })
    }).await??;
    let receipt = capture.receipt();
    Ok((receipt, Some(ReturnedFile::ProjectZip(capture))))
}

const WEB_CACHE_TTL_SECONDS: i64 = 900;

struct SingleflightSlot {
    notify: Arc<tokio::sync::Notify>,
    done: std::sync::atomic::AtomicBool,
}

type WebSingleflightKey = (PathBuf, String, String, String);

static WEB_SINGLEFLIGHT: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<WebSingleflightKey, Arc<SingleflightSlot>>>,
> = std::sync::OnceLock::new();

struct SingleflightLeaderGuard {
    key: WebSingleflightKey,
    slot: Arc<SingleflightSlot>,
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
        self.slot
            .done
            .store(true, std::sync::atomic::Ordering::Release);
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
        done: std::sync::atomic::AtomicBool::new(false),
    });
    guard.insert(key.clone(), Arc::clone(&slot));
    SingleflightClaim::Leader(SingleflightLeaderGuard { key, slot })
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
    if let Some(obj) = cached.as_object_mut() {
        obj.insert("cached".into(), json!(true));
        obj.insert("cached_from_actor".into(), json!(entry.actor));
        obj.insert("original_observed_at".into(), json!(entry.stored_at));
    }
    Ok(Some(cached))
}

async fn run_cached_web_effect<F, Fut>(
    root: &Path,
    work: &str,
    actor: &str,
    tool: &str,
    cache_key: Option<String>,
    execute: F,
) -> Result<(Value, Option<ReturnedFile>)>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(Value, Option<ReturnedFile>)>>,
{
    let Some(key) = cache_key else {
        return execute().await;
    };
    let sf_key = (
        canonical_state_root(root),
        work.to_owned(),
        tool.to_owned(),
        key.clone(),
    );
    let mut execute = Some(execute);
    loop {
        if control_stopped_async(root, work, actor).await {
            return Err(failure("Operation interrupted by workspace control"));
        }
        {
            let store = Store::open(root)?;
            if let Some(cached) = lookup_cached_web_receipt(&store.db, work, tool, &key)? {
                return Ok((cached, None));
            }
        }
        match claim_web_singleflight(sf_key.clone()) {
            SingleflightClaim::Leader(_leader_guard) => {
                {
                    let store = Store::open(root)?;
                    if let Some(cached) = lookup_cached_web_receipt(&store.db, work, tool, &key)? {
                        return Ok((cached, None));
                    }
                }
                let run = execute.take().expect("web effect executes once");
                let (mut receipt, file) = run().await?;
                if receipt["success"] == true {
                    let mut store = Store::open(root)?;
                    let work_owned = work.to_owned();
                    let tool_owned = tool.to_owned();
                    let key_owned = key.clone();
                    let actor_owned = actor.to_owned();
                    let retained_receipt =
                        retry_busy_transaction_once_async(&mut store, move |db| {
                            if let Some(returned) = file {
                                returned.retain(db, &mut receipt)?;
                            }
                            let receipt_digest = store::put(db, &receipt)?;
                            store::put_web_cache(
                                db,
                                &work_owned,
                                &tool_owned,
                                &key_owned,
                                &receipt_digest,
                                &actor_owned,
                                now(),
                            )?;
                            Ok(receipt)
                        })
                        .await?;
                    return Ok((retained_receipt, None));
                }
                return Ok((receipt, file));
            }
            SingleflightClaim::Wait(slot) => {
                let notified = slot.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if slot.done.load(std::sync::atomic::Ordering::Acquire) {
                    continue;
                }
                loop {
                    tokio::select! {
                        _ = &mut notified => break,
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if slot.done.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            if control_stopped_async(root, work, actor).await {
                                return Err(failure("Operation interrupted by workspace control"));
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn fetch_source(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let parsed: super::web::Fetch = serde_json::from_value(input)?;
    let key = super::web::cache_key(&parsed);
    run_cached_web_effect(root, work, actor, "web.fetch", key, || async move {
        let controls = Store::open(root)?;
        let (receipt, body) = super::web::fetch(parsed, move || {
            control_observation(&controls, work, actor).is_some()
        })
        .await?;
        Ok((receipt, body.map(ReturnedFile::Web)))
    })
    .await
}

async fn search_web(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let parsed: super::web_search::Search = serde_json::from_value(input)?;
    let key = super::web_search::cache_key(&parsed);
    run_cached_web_effect(root, work, actor, "web.search", key, || async move {
        let ws = Store::open(root)
            .ok()
            .and_then(|store| config(&store).ok())
            .map(|c| c.working_directory);
        let (receipt, output) = super::web_search::search(parsed, ws.as_deref(), || {
            control_stopped_async(root, work, actor)
        })
        .await?;
        Ok((receipt, output.map(ReturnedFile::WebSearch)))
    })
    .await
}

async fn browse_web(
    root: &Path,
    work: &str,
    actor: &str,
    input: Value,
) -> Result<(Value, Option<ReturnedFile>)> {
    let parsed: super::web_browse::Browse = serde_json::from_value(input)?;
    let key = super::web_browse::cache_key(&parsed);
    run_cached_web_effect(root, work, actor, "web.browse", key, || async move {
        let ws = Store::open(root)
            .ok()
            .and_then(|store| config(&store).ok())
            .map(|c| c.working_directory);
        let (receipt, output) = super::web_browse::browse_async(parsed, ws.as_deref(), || {
            control_stopped_async(root, work, actor)
        })
        .await?;
        Ok((receipt, output.map(ReturnedFile::WebBrowse)))
    })
    .await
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
    let key = canonical_state_root(root);
    let map = WORKSPACE_MUTATION_LOCKS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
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
    if !store::has_table(db, "object_provenance")? {
        return Ok(());
    }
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

async fn effects(root: &Path, actor: &str, selected_work: &str) -> Result<()> {
    let mut store = Store::open(root)?;
    loop {
        let pending_rows: Vec<(String, String, String, String)> = {
            let mut stmt = store.db.prepare_cached(
                "SELECT id,work,invocation,operation FROM outbox
                 WHERE actor=?1 AND work=?2 AND state='pending'
                 ORDER BY rowid
                 LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(
                    params![actor, selected_work, MAX_CONCURRENT_READ_WEB_EFFECTS as i64],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        if pending_rows.is_empty() {
            return Ok(());
        }
        // Batch up to 4 contiguous parallel-safe read/web outbox effects while keeping
        // mutating tools (`workspace.write`, `command.local`, etc.) strictly ordered.
        let mut candidate_batch: Vec<(String, String, String, Operation)> =
            Vec::with_capacity(pending_rows.len());
        for (effect, work, invocation, operation_digest) in pending_rows {
            let op: Operation = store::object(&store.db, &operation_digest)?;
            if candidate_batch.is_empty() {
                let parallel_safe = is_parallel_safe_outbox_tool(&op.tool);
                candidate_batch.push((effect, work, invocation, op));
                if !parallel_safe {
                    break;
                }
            } else if is_parallel_safe_outbox_tool(&op.tool) {
                candidate_batch.push((effect, work, invocation, op));
            } else {
                break;
            }
        }
        let first_work = candidate_batch[0].1.clone();
        if control_observation(&store, &first_work, actor).is_some() {
            return Ok(());
        }
        // Operation-aware workspace RwLock BEFORE transitioning outbox state to
        // `'dispatched'` so stop signals leave rows cleanly `'pending'`:
        // scratch/receiving commands take no lock, read-only workspace tools and
        // per-file `workspace.write`/`workspace.edit` (serialized per-path via
        // `with_file_write_lock` in `workspace.rs` + DB OCC) share `.read()`,
        // and workspace-wide commands / bulk mutations serialize via `.write()`.
        let batch_lock_mode =
            candidate_batch
                .iter()
                .fold(WorkspaceLockMode::None, |acc, (_, _, _, op)| {
                    match (acc, workspace_lock_mode(op)) {
                        (WorkspaceLockMode::Write, _) | (_, WorkspaceLockMode::Write) => {
                            WorkspaceLockMode::Write
                        }
                        (WorkspaceLockMode::Read, _) | (_, WorkspaceLockMode::Read) => {
                            WorkspaceLockMode::Read
                        }
                        _ => WorkspaceLockMode::None,
                    }
                });
        let _ws_mutation_guard = match batch_lock_mode {
            WorkspaceLockMode::None => None,
            WorkspaceLockMode::Read => {
                let lock = workspace_mutation_lock(root);
                let acquire = lock.read_owned();
                tokio::pin!(acquire);
                let guard = loop {
                    tokio::select! {
                        g = &mut acquire => break g,
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if control_stopped_async(root, &first_work, actor).await {
                                return Ok(());
                            }
                        }
                    }
                };
                Some(WorkspaceLockGuard::Read(guard))
            }
            WorkspaceLockMode::Write => {
                let lock = workspace_mutation_lock(root);
                let acquire = lock.write_owned();
                tokio::pin!(acquire);
                let guard = loop {
                    tokio::select! {
                        g = &mut acquire => break g,
                        _ = tokio::time::sleep(DISPATCH_WAIT_POLL_INTERVAL) => {
                            if control_stopped_async(root, &first_work, actor).await {
                                return Ok(());
                            }
                        }
                    }
                };
                Some(WorkspaceLockGuard::Write(guard))
            }
        };
        let (dispatched_batch, any_superseded) = retry_busy_transaction_async(&mut store, |db| {
            let mut dispatched = Vec::with_capacity(candidate_batch.len());
            let mut superseded = false;
            for (effect, work, invocation, op) in &candidate_batch {
                if store::stopped(db, work, actor)?.is_some()
                    || crate::process_control::signal().is_some()
                {
                    break;
                }
                let source = source_snapshot(db, invocation)?;
                if let Some((scope, control_ref, cancel_reason)) =
                    canceled_control_since(db, work, actor, &source.data["control_versions"])?
                {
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
                            actor,
                            actor,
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
                let current = store::required(db, "persona", actor)?;
                let mandate = store::required(db, "work", work)?;
                let persona_changed = current.reference.revision != source.persona_revision
                    && !(op.tool != "persona.assess"
                        && source.persona_revision.checked_add(1)
                            == Some(current.reference.revision)
                        && store::written_by(db, &current, invocation)?);
                let work_changed =
                    snapshot_work_reference(&source.data) != Some(mandate.reference.handle().as_str());
                if persona_changed || work_changed {
                    let result = store::put(db, &json!({"dispatched":false,"success":false,
                        "reason":"The mandate or the persona configuration changed before dispatch. Reconsider the effect in a fresh decision.",
                        "current_persona":current.reference.handle(),"current_work":mandate.reference.handle()}))?;
                    db.execute(
                        "UPDATE outbox SET state='superseded',result=?2 WHERE id=?1 AND state='pending'",
                        params![effect, result],
                    )?;
                    store::clear_outbox_claims_for(db, effect)?;
                    store::event(
                        db,
                        work,
                        actor,
                        actor,
                        "tool_result",
                        &json!({"operation":op.id,"tool":op.tool,"effect":effect,
                            "result":format!("object:{result}"),"context":"complete"}),
                        Some(invocation),
                    )?;
                    superseded = true;
                    continue;
                }
                let changed = db.execute(
                    "UPDATE outbox SET state='dispatched' WHERE id=?1 AND state='pending'",
                    [effect.as_str()],
                )?;
                if changed != 1 {
                    return Err(failure("effect dispatch lost ownership"));
                }
                dispatched.push((effect.clone(), work.clone(), invocation.clone(), op.clone()));
            }
            Ok((dispatched, superseded))
        })
        .await?;
        if any_superseded {
            notify_workspace_wakeup(root);
        }
        if dispatched_batch.is_empty() {
            if control_observation(&store, &first_work, actor).is_some() {
                return Ok(());
            }
            continue;
        }
        let completed_batch: Vec<(String, String, String, Operation, Value, Option<ReturnedFile>)> =
            if dispatched_batch.len() == 1 {
                let (effect, work, invocation, op) = dispatched_batch.into_iter().next().unwrap();
                let result = execute_outbox_effect(root, &work, actor, &invocation, op.clone()).await;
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
                    let root_owned = root.to_owned();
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
        let completed_logs = retry_busy_transaction_once_async(&mut store, move |db| {
            let mut logs = Vec::with_capacity(completed_batch.len());
            for (effect, work, invocation, op, mut value, file) in completed_batch {
                if let Some(file) = file {
                    if let Err(retain_err) = file.retain(db, &mut value) {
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
                    let final_head = value["error"].is_null().then(|| {
                        value["sha256"]
                            .as_str()
                            .zip(value["bytes"].as_u64().and_then(|b| usize::try_from(b).ok()))
                    }).flatten();
                    if let Some(path) = norm_path {
                        store::clear_workspace_file_outbox(db, &path, &effect, final_head, now())?;
                    } else {
                        store::clear_outbox_claims_for(db, &effect)?;
                    }
                }
                let event_seq = store::event(
                    db,
                    &work,
                    actor,
                    actor,
                    "tool_result",
                    &json!({"operation":op.id,"tool":op.tool,"effect":effect,"result":format!("object:{digest}"),"context":"complete"}),
                    Some(&invocation),
                )?;
                record_tool_result_provenance(
                    db,
                    &work,
                    actor,
                    &op.tool,
                    &digest,
                    &value,
                    event_seq,
                )?;
                if op.tool == "command.local" {
                    if let Err(check_err) = super::commands::local::publish_receiving_check(
                        db,
                        actor,
                        &invocation,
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
                let result_digest = crate::store::sha256_bytes(&serde_json::to_vec(&value)?);
                logs.push((op.tool, effect, result_digest));
            }
            Ok(logs)
        })
        .await?;
        notify_workspace_wakeup(root);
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
                        .and_then(|p| super::web_browse::cache_key(&p))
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
            if cached["success"] != true {
                return Ok(None);
            }
            let min_ttl = now().saturating_sub(WEB_CACHE_TTL_SECONDS);
            if entry.actor == actor && entry.stored_at >= inv_created {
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
            let snapshot: Snapshot = store::object(&store.db, &source)?;
            if crate::process_control::signal().is_some()
                || store::stopped(&store.db, &snapshot.work, &snapshot.actor)?.is_some()
                || snapshot_is_stale(&store.db, &snapshot)?
            {
                cancel_responded_invocation(store, &call)?;
                continue;
            }
            if reject(store, &snapshot, &error.to_string())? {
                emit_runner_jsonl(json!({
                    "event": "decision_rejected",
                    "work": snapshot.work,
                    "actor": snapshot.actor,
                    "invocation": snapshot.invocation,
                    "reason": sanitize_user_facing_error_for_db(&store.db, &error.to_string()),
                }));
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

fn register_workspace_wakeup(root: &Path) -> (Arc<tokio::sync::Notify>, WorkspaceWakeupGuard) {
    let key = canonical_state_root(root);
    let notify = Arc::new(tokio::sync::Notify::new());
    let map = WORKSPACE_WAKEUPS
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, weak| weak.strong_count() > 0);
        guard.insert(key.clone(), Arc::downgrade(&notify));
    }
    let guard = WorkspaceWakeupGuard {
        key,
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
        guard
            .get(root)
            .and_then(std::sync::Weak::upgrade)
            .or_else(|| {
                let canon = canonical_state_root(root);
                guard.get(&canon).and_then(std::sync::Weak::upgrade)
            })
    };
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

async fn drive(root:&Path,watch:bool,work:Option<&str>,actor:Option<&str>,from_activity:Option<&str>,finish:Option<&std::sync::atomic::AtomicBool>)->Result<Value> {
    let mut store = Store::open(root)?;
    let _lock = RunnerLock::acquire(&store.root)?;
    let _browser_workers_guard = BrowserWorkersShutdownGuard::enter();
    if from_activity.is_some() && (work.is_some() || actor.is_some()) {
        return Err(failure("Choose an activity tree or an exact work/persona filter"));
    }
    if let Some(id)=work.or(from_activity){store::required(&store.db,"work",id)?;}
    if let Some(id)=actor{store::required(&store.db,"persona",id)?;}
    if let (Some(work),Some(actor))=(work,actor){store::required(&store.db,"participation",&format!("{work}/{actor}"))?;}
    let scope=super::live::RunScope::selected(work,actor,from_activity);
    // A failure to publish optional Studio observations cannot prevent work.
    let mut owner=super::live::SessionOwner::publish(&store.root,scope,watch).map_err(|e| {
        emit_runner_jsonl(json!({"event":"runner_observation_publish_failed","error":sanitize_user_facing_error(&e.to_string())}));
        e
    }).ok();
    recover(&mut store,work.or(from_activity),actor)?;
    let mut tree = from_activity.map(super::activity_tree::Tree::new);
    let root = store.root.clone();
    let (wakeup, _wakeup_guard) = register_workspace_wakeup(&root);
    let mut busy = std::collections::BTreeMap::new();
    let mut tasks = tokio::task::JoinSet::new();
    let mut task_owners: std::collections::HashMap<tokio::task::Id, (String, String, Value)> =
        std::collections::HashMap::new();
    let mut served = std::collections::BTreeMap::new();
    let mut scheduling_order = 0u64;
    let mut observed_signal = None;
    let mut finish_requested = false;
    let mut last_checkpoint = std::time::Instant::now();
    let mut last_data_version: Option<i64> = None;
    let mut next_wake = None::<i64>;
    let mut pending_child_recoveries: Vec<String> = Vec::new();
    loop {
        if let Some(signal) = crate::process_control::signal() {
            if observed_signal != Some(signal) {
                retry_busy_transaction_async(&mut store, |db| {
                    if !runtime_pause_blocked_by_existing_control(db, "global")? {
                        super::controls::change(
                            db,
                            "global",
                            "paused",
                            signal,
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
        let scan_outcome = (|| -> Result<_> {
            let version = data_version(&store.db)?;
            let skip_scan = !tasks.is_empty()
                && last_data_version == Some(version)
                && next_wake.is_none_or(|t| now() < t);
            if skip_scan {
                return Ok(None);
            }
            refresh_workspace_control_cache_from_db(&root, &store.db);
            if let Some(tree) = &mut tree {
                loop {
                    while let Some(child) = pending_child_recoveries.first().cloned() {
                        recover(&mut store, Some(&child), None)?;
                        pending_child_recoveries.remove(0);
                    }
                    let added = tree.refresh(&store.db)?;
                    if added.is_empty() {
                        break;
                    }
                    pending_child_recoveries.extend(added);
                }
            }
            let released =
                finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
            let session = owner.as_ref().map(|o| o.id.as_str());
            let next_finish_requested =
                finish_requested || super::live::finish_requested(&store.db, session)?;
            let shutting_down =
                released || next_finish_requested || crate::process_control::signal().is_some();
            let draining = admission_paused(&store.db)?;
            let retired_personas: BTreeSet<String> = store::list(&store.db, "persona")?
                .into_iter()
                .filter(|r| r.body["lifecycle"].as_str() == Some("retired"))
                .map(|r| r.reference.id)
                .collect();
            let mut orphan_responded: Vec<(String, String, String, String)> = Vec::new();
            if !shutting_down {
                let mut q = store.db.prepare(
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
                drop(q);
                for (call_id, inv_work, inv_actor, snapshot_digest) in rows {
                    if work.is_some_and(|w| w != inv_work)
                        || tree.as_ref().is_some_and(|t| !t.contains(&inv_work))
                        || actor.is_some_and(|a| a != inv_actor)
                        || retired_personas.contains(&inv_actor)
                        || busy.contains_key(&inv_actor)
                        || store::stopped(&store.db, &inv_work, &inv_actor)?.is_some()
                    {
                        continue;
                    }
                    orphan_responded.push((call_id, inv_work, inv_actor, snapshot_digest));
                }
            }
            // A narrow run leaves other activities' interrupted dispatches and
            // retained responses intact. Those actors still have outstanding authority.
            let occupied: BTreeSet<String> = {
                let mut q = store.db.prepare(
                    "SELECT actor FROM invocations WHERE state IN ('prepared','dispatched','responded','probe_prepared','probe_dispatched') UNION SELECT actor FROM outbox WHERE state='dispatched'",
                )?;
                let mut actors = BTreeSet::new();
                for row in q.query_map([], |r| r.get::<_, String>(0))? {
                    actors.insert(row?);
                }
                actors
            };
            let all_parts: Vec<Participation> = store::list(&store.db, "participation")?
                .into_iter()
                .map(|record| -> Result<Participation> { Ok(serde_json::from_value(record.body)?) })
                .collect::<Result<Vec<_>>>()?;
            let mut eligible = Vec::new();
            let mut scan_next_wake = None::<i64>;
            let mut scan_retry_wake = None::<i64>;
            for part in all_parts {
                if part.declined
                    || part.departure.is_some()
                    || part.closed_by_activity.is_some()
                    || retired_personas.contains(&part.persona)
                    || work.is_some_and(|w| w != part.work)
                    || tree.as_ref().is_some_and(|t| !t.contains(&part.work))
                    || actor.is_some_and(|a| a != part.persona)
                    || busy.contains_key(&part.persona)
                    || occupied.contains(&part.persona)
                    || store::stopped(&store.db, &part.work, &part.persona)?.is_some()
                {
                    continue;
                }
                let pending: i64 = store.db.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE actor=?1 AND work=?2 AND state='pending'",
                    params![part.persona, part.work],
                    |r| r.get(0),
                )?;
                let mut ready = !draining
                    && (part.pending_resume.is_some()
                        || match &part.continuation {
                            Continuation::Ready { .. } => true,
                            Continuation::Stop { .. } => false,
                            Continuation::Wait { .. } => {
                                let effective_wake =
                                    super::peer_wait::effective_wake_at_unix(&store.db, &part)?;
                                let now_ts = now();
                                if let Some(t) = effective_wake.filter(|t| *t > now_ts) {
                                    scan_next_wake =
                                        Some(scan_next_wake.map_or(t, |prior| prior.min(t)));
                                }
                                effective_wake.is_some_and(|t| t <= now_ts)
                                    || store::waiting_arrival(&store.db, &part)?
                            }
                        });
                if ready {
                    if let Some(recovery) =
                        recovery::pending_for_work(&store.db, Some(&part.work), &part.persona)?
                    {
                        let not_before = recovery["not_before_unix"]
                            .as_i64()
                            .ok_or_else(|| failure("invalid retained inference recovery time"))?;
                        if now() < not_before {
                            ready = false;
                            scan_next_wake = Some(
                                scan_next_wake.map_or(not_before, |prior| prior.min(not_before)),
                            );
                            scan_retry_wake = Some(
                                scan_retry_wake.map_or(not_before, |prior| prior.min(not_before)),
                            );
                        }
                    }
                }
                if ready {
                    if let Some(not_before) =
                        recovery::pending_rejection(&store.db, &part.work, &part.persona)?
                    {
                        ready = false;
                        scan_next_wake = Some(
                            scan_next_wake.map_or(not_before, |prior| prior.min(not_before)),
                        );
                        scan_retry_wake = Some(
                            scan_retry_wake.map_or(not_before, |prior| prior.min(not_before)),
                        );
                    }
                }
                if !shutting_down && (pending > 0 || ready) {
                    // Earlier accepted effects can take time and deliver new events.
                    // Recheck continuation and admission after they settle.
                    eligible.push((part.persona, part.work, pending == 0 && ready));
                }
            }
            eligible.sort_by_key(|(actor, work, _)| {
                served
                    .get(&(actor.clone(), work.clone()))
                    .copied()
                    .unwrap_or(0)
            });
            let mut work_closures = std::collections::HashMap::<String, Value>::new();
            for (_, work_id, _, _) in &orphan_responded {
                if !work_closures.contains_key(work_id) {
                    let closure = store::head(&store.db, "work", work_id)?
                        .map(|w| w.body["last_dissolution"].clone())
                        .unwrap_or(Value::Null);
                    work_closures.insert(work_id.clone(), closure);
                }
            }
            for (_, work_id, _) in &eligible {
                if !work_closures.contains_key(work_id) {
                    let closure = store::required(&store.db, "work", work_id)?.body
                        ["last_dissolution"]
                        .clone();
                    work_closures.insert(work_id.clone(), closure);
                }
            }
            Ok(Some((
                version,
                next_finish_requested,
                shutting_down,
                draining,
                scan_next_wake,
                scan_retry_wake,
                orphan_responded,
                eligible,
                work_closures,
            )))
        })();
        let scan_data = match scan_outcome {
            Ok(data) => data,
            Err(err) if is_transient_sqlite_busy(&err) => {
                drop(err);
                last_data_version = None;
                tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                continue;
            }
            Err(err) => return Err(err),
        };
        if let Some((
            version,
            next_finish_requested,
            shutting_down,
            draining,
            scan_next_wake,
            scan_retry_wake,
            orphan_responded,
            eligible,
            work_closures,
        )) = scan_data
        {
            finish_requested = next_finish_requested;
            next_wake = scan_next_wake;
            for (call_id, work, actor, snapshot_digest) in orphan_responded {
                if finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                    break;
                }
                if busy.contains_key(&actor) {
                    continue;
                }
                let prior_closure = work_closures
                    .get(&work)
                    .cloned()
                    .unwrap_or(Value::Null);
                busy.insert(actor.clone(), work.clone());
                let owner_entry = (actor.clone(), work.clone(), prior_closure.clone());
                let root = root.clone();
                let handle = tasks.spawn(async move {
                    let result = async {
                        adopt_orphaned_responded(&root, &work, &actor, &call_id, &snapshot_digest)
                            .await?;
                        effects(&root, &actor, &work).await?;
                        Ok::<(), super::Error>(())
                    }
                    .await;
                    (actor, work, prior_closure, result)
                });
                task_owners.insert(handle.id(), owner_entry);
            }
            let session = owner.as_ref().map(|o| o.id.as_str());
            for (actor, work, ready) in eligible {
                if finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                    break;
                }
                if busy.contains_key(&actor) {
                    continue;
                }
                let prior_closure = work_closures
                    .get(&work)
                    .cloned()
                    .unwrap_or(Value::Null);
                busy.insert(actor.clone(), work.clone());
                scheduling_order = scheduling_order
                    .checked_add(1)
                    .ok_or_else(|| failure("scheduler order overflow"))?;
                served.insert((actor.clone(), work.clone()), scheduling_order);
                let owner_entry = (actor.clone(), work.clone(), prior_closure.clone());
                let root = root.clone();
                let session = session.map(str::to_owned);
                let handle = tasks.spawn(async move {
                    let result = async {
                        if ready {
                            decision(&root, &work, &actor, session.as_deref()).await?;
                        }
                        effects(&root, &actor, &work).await?;
                        Ok::<(), super::Error>(())
                    }
                    .await;
                    (actor, work, prior_closure, result)
                });
                task_owners.insert(handle.id(), owner_entry);
            }
            if let Some(owner) = &mut owner {
                owner.update_workers(&busy);
            }
            let finish_now =
                finish.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
            last_data_version = Some(version);
            if tasks.is_empty() && !draining && !shutting_down && !finish_now && !watch && scan_retry_wake.is_none() {
                match data_version(&store.db) {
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
                && ((draining && !watch) || (!watch && scan_retry_wake.is_none()) || shutting_down)
            {
                break;
            }
            // In a quiet workspace, wait for a commit or the earliest actual timer
            // without repeatedly decoding every participation, outcome and request.
            if tasks.is_empty() {
                if last_checkpoint.elapsed() >= std::time::Duration::from_secs(30) {
                    let _ = store.checkpoint_passive();
                    last_checkpoint = std::time::Instant::now();
                }
                loop {
                    match data_version(&store.db) {
                        Ok(current_version) if current_version != version => break,
                        Ok(_) => {}
                        Err(err) if is_transient_sqlite_busy(&err) => {
                            drop(err);
                            tokio::time::sleep(sqlite_busy_backoff_duration(2, 80, 200)).await;
                            break;
                        }
                        Err(err) => return Err(err),
                    }
                    if !next_wake.is_none_or(|t| now() < t)
                        || finish
                            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                        || crate::process_control::signal().is_some()
                    {
                        break;
                    }
                    if last_checkpoint.elapsed() >= std::time::Duration::from_secs(30) {
                        let _ = store.checkpoint_passive();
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
                let (succeeded_worker, failed): (
                    Option<(String, String)>,
                    Option<(String, String, Value, String, bool)>,
                ) = match joined {
                    Ok((id, (actor, work, prior_closure, result))) => {
                        task_owners.remove(&id);
                        busy.remove(&actor);
                        match result {
                            Ok(()) => (Some((actor, work)), None),
                            Err(e) => {
                                let is_busy = is_transient_sqlite_busy(&e);
                                (None, Some((actor, work, prior_closure, e.to_string(), is_busy)))
                            }
                        }
                    }
                    Err(join_err) => {
                        let id = join_err.id();
                        let failed = task_owners.remove(&id).map(|(actor, work, prior_closure)| {
                            busy.remove(&actor);
                            (
                                actor,
                                work,
                                prior_closure,
                                format!("worker task panicked or aborted: {join_err}"),
                                false,
                            )
                        });
                        (None, failed)
                    }
                };
                if let Some((actor, work)) = succeeded_worker {
                    match cleanup_worker_leftovers_async(&mut store, &root, &work, &actor).await {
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
                            last_data_version = None;
                        }
                        Err(err) => return Err(err),
                    }
                }
                if let Some((actor, work, prior_closure, raw_error_msg, is_busy)) = failed {
                    if is_busy {
                        // Never auto-pause a persona on transient SQLite lock contention;
                        // clean non-responded leftovers best-effort and retry on the next scan.
                        let _ = cleanup_worker_leftovers_async(&mut store, &root, &work, &actor).await;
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
                    let error_msg = sanitize_user_facing_error_for_db(&store.db, &raw_error_msg);
                    let (event, cleaned_calls): (Option<&'static str>, Vec<String>) = retry_busy_transaction_async(&mut store, |db| {
                        let activity = store::required(db, "work", &work)?;
                        let ended = activity.body["phase"] == "dissolved"
                            || activity.body["last_dissolution"] != prior_closure;
                        let externally_stopped = crate::process_control::signal().is_some()
                            || store::stopped(db, &work, &actor)?.is_some();
                        let cleaned_calls = cleanup_worker_invocations_tx(
                            db,
                            &work,
                            &actor,
                            !ended && externally_stopped,
                        )?;
                        reconcile_dispatched_outbox(
                            db,
                            Some(&work),
                            Some(&actor),
                            !ended && externally_stopped,
                        )?;
                        if ended {
                            store::event(
                                db,
                                &work,
                                "runtime",
                                &actor,
                                "activity_execution_ended",
                                &json!({"error":error_msg,"automatic_retry":false,"dissolution":activity.body["last_dissolution"]}),
                                None,
                            )?;
                            return Ok((Some("activity_execution_ended"), cleaned_calls));
                        }
                        if externally_stopped {
                            return Ok((None, cleaned_calls));
                        }
                        pause(db, &actor, &error_msg, None)?;
                        store::event(
                            db,
                            &work,
                            "runtime",
                            &actor,
                            "runner_failure",
                            &json!({"error":error_msg,"automatic_retry":false,"dissolution":activity.body["last_dissolution"]}),
                            None,
                        )?;
                        Ok((Some("runner_failure"), cleaned_calls))
                    }).await?;
                    for call in cleaned_calls {
                        super::live::remove(&root, &call);
                    }
                    if let Some(event) = event {
                        emit_runner_jsonl(json!({"event":if event=="runner_failure" {"persona_paused"} else {event},"work":work,"actor":actor,"reason":error_msg}));
                    }
                }
            },
            _ = wakeup.notified() => {
                last_data_version = None;
            },
            _=tokio::time::sleep(std::time::Duration::from_millis(200))=>{},
        }
    }
    let _ = store.checkpoint_truncate();
    store.status()
}
