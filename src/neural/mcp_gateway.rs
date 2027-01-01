//! Embedded Streamable-HTTP MCP 2026-07-28 & 2025-11-25 Gateway with OAuth 2.1 PKCE + DCR.

use crate::neural::{store::Store, tunnel_manager, web_handoff, workcell};
use crate::protocol::mcp::{
    handle_static_mcp_method, is_jsonrpc_notification, is_valid_chrome_extension_origin,
    oauth_authorization_server_metadata, oauth_protected_resource_metadata,
    validate_host_and_origin, MCP_VERSION_2025, MCP_VERSION_2026,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use url::{form_urlencoded, Url};

pub const CONSULTATION_WAIT_BOUND: Duration = Duration::from_secs(20);
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 128;
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const OAUTH_AUTH_CODE_TTL: Duration = Duration::from_secs(300);
const OAUTH_ACCESS_TOKEN_TTL: Duration = Duration::from_secs(3600);
const MAX_OAUTH_CLIENTS: usize = 256;
const MAX_OAUTH_AUTH_CODES: usize = 512;
const MAX_OAUTH_ACCESS_TOKENS: usize = 1024;
const MAX_OAUTH_REFRESH_TOKENS: usize = 1024;
const ACTIVE_BROWSER_CLAIM_TTL_SECS: i64 = 7200;
const DEFAULT_OAUTH_SCOPE: &str = "workcell:consult workcell:status";
pub const DEFAULT_EMBEDDED_MCP_PORT: u16 = 18090;
pub const EMBEDDED_MCP_PORT_POOL_START: u16 = 18090;
pub const EMBEDDED_MCP_PORT_POOL_END: u16 = 18099;
pub const BROWSER_BRIDGE_HEADER: &str = "x-ai-personas-bridge";
pub const BROWSER_BRIDGE_HEADER_VALUE: &str = "gemini-acp-v1";
const BROWSER_BRIDGE_TTL_SECS: i64 = 60;
const MAX_BROWSER_ACP_EVENTS: usize = 128;
const MAX_BROWSER_ACP_EVENT_TEXT_CHARS: usize = 256;
const RECENTLY_CLEARED_TASK_WINDOW: Duration = Duration::from_secs(5);
const RECENTLY_CLEARED_TASK_RETENTION: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserAcpSessionInfo {
    pub task_id: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_url: Option<String>,
    #[serde(default)]
    pub stream_bytes: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BrowserBridgeStatus {
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_version: Option<String>,
    #[serde(default)]
    pub active_gemini_tabs: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_plan: Option<String>,
    #[serde(default)]
    pub last_heartbeat_unix: i64,
    #[serde(default)]
    pub active_sessions: Vec<BrowserAcpSessionInfo>,
    #[serde(default)]
    pub circuit_breaker_until_unix: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub circuit_breaker_reason: Option<String>,
    #[serde(default)]
    pub circuit_breaker_cleared_at_unix: i64,
    #[serde(default)]
    pub last_browser_task_unix: i64,
}

pub const EXPECTED_BROWSER_EXTENSION_VERSION: &str = "0.2.5";

#[derive(Clone, Debug, PartialEq, Eq)]
enum ExtensionPreIdent<'a> {
    Numeric(u128),
    AlphaNum(&'a str),
}

impl Ord for ExtensionPreIdent<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNum(_)) => std::cmp::Ordering::Less,
            (Self::AlphaNum(_), Self::Numeric(_)) => std::cmp::Ordering::Greater,
            (Self::AlphaNum(a), Self::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for ExtensionPreIdent<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedExtensionVersion<'a> {
    core: [u64; 4],
    prerelease: Vec<ExtensionPreIdent<'a>>,
}

fn parse_extension_version(raw: &str) -> Option<ParsedExtensionVersion<'_>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let s = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if s.is_empty() {
        return None;
    }

    let (without_build, build_meta) = match s.split_once('+') {
        Some((head, meta)) => (head, Some(meta)),
        None => (s, None),
    };
    if let Some(meta) = build_meta {
        if meta.is_empty() {
            return None;
        }
        for ident in meta.split('.') {
            if ident.is_empty()
                || !ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return None;
            }
        }
    }

    let (core_str, prerelease_str) = match without_build.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (without_build, None),
    };

    let mut core = [0u64; 4];
    let mut seg_count = 0usize;
    for seg in core_str.split('.') {
        if seg_count >= 4
            || seg.is_empty()
            || !seg.bytes().all(|b| b.is_ascii_digit())
            || (seg.len() > 1 && seg.starts_with('0'))
        {
            return None;
        }
        core[seg_count] = seg.parse::<u64>().ok()?;
        seg_count += 1;
    }
    if seg_count == 0 {
        return None;
    }

    let mut prerelease = Vec::new();
    if let Some(pre) = prerelease_str {
        if pre.is_empty() {
            return None;
        }
        for ident in pre.split('.') {
            if ident.is_empty()
                || !ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return None;
            }
            if ident.bytes().all(|b| b.is_ascii_digit()) {
                if ident.len() > 1 && ident.starts_with('0') {
                    return None;
                }
                prerelease.push(ExtensionPreIdent::Numeric(ident.parse::<u128>().ok()?));
            } else {
                prerelease.push(ExtensionPreIdent::AlphaNum(ident));
            }
        }
    }

    Some(ParsedExtensionVersion { core, prerelease })
}

/// Compare two extension version strings using SemVer 2.0.0 precedence plus Chrome MV3
/// 1–4 numeric core segments, optional leading `v`/`V`, ignored `+build` metadata, and
/// standard pre-release ordering. Returns `None` if either version is empty or malformed.
pub fn compare_extension_versions(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let pa = parse_extension_version(a)?;
    let pb = parse_extension_version(b)?;
    match pa.core.cmp(&pb.core) {
        std::cmp::Ordering::Equal => {}
        ord => return Some(ord),
    }
    match (pa.prerelease.is_empty(), pb.prerelease.is_empty()) {
        (true, true) => Some(std::cmp::Ordering::Equal),
        (false, true) => Some(std::cmp::Ordering::Less),
        (true, false) => Some(std::cmp::Ordering::Greater),
        (false, false) => Some(pa.prerelease.cmp(&pb.prerelease)),
    }
}

/// Returns `true` only when `reported` parses cleanly and is strictly older than `expected`.
/// Fails closed (`false`) on `None`, empty, malformed, equal, or newer versions.
pub fn is_extension_version_outdated(reported: Option<&str>, expected: &str) -> bool {
    let Some(rep) = reported.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    matches!(
        compare_extension_versions(rep, expected),
        Some(std::cmp::Ordering::Less)
    )
}

impl BrowserBridgeStatus {
    pub fn is_extension_outdated(&self) -> bool {
        self.connected
            && is_extension_version_outdated(
                self.extension_version.as_deref(),
                EXPECTED_BROWSER_EXTENSION_VERSION,
            )
    }
}

fn is_ascii_version_token(tok: &str) -> bool {
    if tok.is_empty() {
        return false;
    }
    let mut parts = tok.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, None) => true,
        (Some(minor), None) => !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    }
}

fn is_gemini_frontier_ultra_codename(low: &str) -> bool {
    let normalized = low.replace(['_', '-'], " ");
    let tokens: Vec<&str> = normalized
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':')))
        .collect();
    for i in 0..tokens.len() {
        if tokens[i] != "gemini" {
            continue;
        }
        if let Some(&next) = tokens.get(i + 1) {
            if matches!(next, "carbon" | "neon" | "hydrogen") {
                return true;
            }
            if is_ascii_version_token(next) {
                if let Some(&codename) = tokens.get(i + 2) {
                    if matches!(codename, "carbon" | "neon" | "hydrogen") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn is_generic_browser_model(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return true;
    }
    let low = trimmed.to_ascii_lowercase();
    if matches!(low.as_str(), "gemini" | "auto") {
        return true;
    }
    if let Some(rest) = low.strip_prefix("gemini").map(str::trim) {
        let rest = rest
            .trim_start_matches(['·', '•', ':', '-', '|'])
            .trim();
        if matches!(rest, "chat" | "task" | "agent" | "notebook" | "app" | "web" | "auto") {
            return true;
        }
    }
    false
}

fn should_replace_detected_model(existing: Option<&str>, incoming: &str) -> bool {
    let incoming = incoming.trim();
    if incoming.is_empty() {
        return false;
    }
    match existing.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(cur) if cur == incoming => false,
        Some(cur) if is_generic_browser_model(incoming) && !is_generic_browser_model(cur) => false,
        Some(_) => true,
    }
}

fn normalize_detected_browser_plan(raw: &str) -> Option<&'static str> {
    let low = raw.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    if low.contains("ultra") || is_gemini_frontier_ultra_codename(&low) {
        Some("ultra")
    } else if low.contains("advanced") {
        Some("advanced")
    } else if low == "pro"
        || low
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == "pro")
        || low.contains("geminipro")
    {
        Some("pro")
    } else if low.contains("standard")
        || low == "free"
        || low
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == "free")
    {
        Some("standard")
    } else {
        None
    }
}

fn infer_browser_plan_from_model(model: &str) -> Option<&'static str> {
    normalize_detected_browser_plan(model)
}

fn sync_browser_detected_plan(
    status: &mut BrowserBridgeStatus,
    explicit_plan: Option<&str>,
    incoming_model: Option<&str>,
) -> bool {
    let prev_plan = status.detected_plan.clone();
    let normalized_explicit = explicit_plan.and_then(normalize_detected_browser_plan);
    let clean_model = incoming_model.map(str::trim).filter(|s| !s.is_empty());

    if let Some(m) = clean_model {
        if should_replace_detected_model(status.detected_model.as_deref(), m) {
            status.detected_model = Some(m.to_owned());
        }
    }

    if let Some(plan) = normalized_explicit {
        status.detected_plan = Some(plan.to_owned());
    } else if let Some(inferred) = clean_model.and_then(infer_browser_plan_from_model) {
        let cur_norm = status
            .detected_plan
            .as_deref()
            .and_then(normalize_detected_browser_plan);
        // Guard: if detected_plan was explicitly reported as "standard" (upsell CTA detected),
        // model inference must NEVER override "standard" up to "ultra" or "pro".
        let should_upgrade = match cur_norm {
            Some("standard") => false,
            Some(cur) => browser_plan_rank(inferred) > browser_plan_rank(cur),
            None => true,
        };
        if should_upgrade {
            status.detected_plan = Some(inferred.to_owned());
        }
    }

    status.detected_plan != prev_plan
}

fn browser_plan_rank(plan: &str) -> u8 {
    match normalize_detected_browser_plan(plan) {
        Some("ultra") => 3,
        Some("pro") | Some("advanced") => 2,
        Some("standard") => 1,
        _ => 0,
    }
}

fn browser_plan_tier_from_detected(plan: &str) -> Option<crate::fabric::BrowserPlanTier> {
    match normalize_detected_browser_plan(plan)? {
        "ultra" => Some(crate::fabric::BrowserPlanTier::Ultra),
        "pro" | "advanced" => Some(crate::fabric::BrowserPlanTier::Pro),
        "standard" => Some(crate::fabric::BrowserPlanTier::Standard),
        _ => None,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcpBrowserEvent {
    pub seq: u64,
    pub ts_ms: i64,
    pub task_id: String,
    pub session_update: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

#[derive(Clone, Debug)]
struct ActiveBrowserClaim {
    claimant_id: String,
    claimed_at_unix: i64,
}

#[derive(Clone, Debug)]
struct BrowserApiError {
    status: u16,
    body: Value,
}

impl BrowserApiError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: 400,
            body: json!({ "ok": false, "error": msg.into() }),
        }
    }

    fn conflict_already_claimed(msg: impl Into<String>) -> Self {
        Self {
            status: 409,
            body: json!({
                "ok": false,
                "already_claimed": true,
                "conflict": true,
                "error": msg.into(),
            }),
        }
    }

    fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: 409,
            body: json!({
                "ok": false,
                "conflict": true,
                "error": msg.into(),
            }),
        }
    }

    fn circuit_breaker_open(breaker_until_unix: i64, reason: impl Into<String>) -> Self {
        let reason_str = reason.into();
        let error_msg = format!("Gemini Browser ACP circuit breaker is open: {reason_str}");
        Self {
            status: 429,
            body: json!({
                "ok": false,
                "circuit_breaker_open": true,
                "breaker_until_unix": breaker_until_unix,
                "reason": reason_str,
                "error": error_msg,
            }),
        }
    }
}

#[derive(Default)]
struct BrowserBridgeRuntime {
    status: BrowserBridgeStatus,
    hydrated: bool,
    last_persisted_unix: i64,
    next_seq: u64,
    events: VecDeque<AcpBrowserEvent>,
    active_claims: BTreeMap<String, ActiveBrowserClaim>,
    recently_cleared_tasks: BTreeMap<String, std::time::Instant>,
}

impl BrowserBridgeRuntime {
    fn mark_task_cleared(&mut self, task_id: &str) {
        let tid = task_id.trim();
        if tid.is_empty() {
            return;
        }
        let now_inst = std::time::Instant::now();
        self.recently_cleared_tasks.retain(|_, cleared_at| {
            now_inst.saturating_duration_since(*cleared_at) < RECENTLY_CLEARED_TASK_RETENTION
        });
        self.recently_cleared_tasks.insert(tid.to_owned(), now_inst);
    }

    fn clear_recent_tombstone(&mut self, task_id: &str) {
        let tid = task_id.trim();
        if !tid.is_empty() {
            self.recently_cleared_tasks.remove(tid);
        }
    }
}

fn is_task_recently_cleared(
    recently_cleared: &BTreeMap<String, std::time::Instant>,
    task_id: &str,
    heartbeat_started: std::time::Instant,
    now_inst: std::time::Instant,
) -> bool {
    let tid = task_id.trim();
    recently_cleared.get(tid).is_some_and(|cleared_at| {
        *cleared_at >= heartbeat_started
            || now_inst.saturating_duration_since(*cleared_at) < RECENTLY_CLEARED_TASK_WINDOW
    })
}

static BROWSER_BRIDGE_STATES: OnceLock<Mutex<BTreeMap<PathBuf, BrowserBridgeRuntime>>> =
    OnceLock::new();
static BROWSER_BRIDGE_GEN: AtomicU64 = AtomicU64::new(0);
static BROWSER_STREAM_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static BROWSER_CLAIM_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static BROWSER_BRIDGE_PERSIST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub const DEFAULT_BROWSER_CIRCUIT_BREAKER_SECS: u64 = crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS;
pub const SEVERE_BROWSER_CIRCUIT_BREAKER_SECS: u64 = 86_400;
const DEFAULT_BROWSER_CIRCUIT_BREAKER_REASON: &str =
    "Google unusual traffic or rate-limit check detected";

fn parse_browser_max_concurrency(_raw: Option<&str>) -> usize {
    1
}

pub fn browser_max_concurrency() -> usize {
    let raw = std::env::var("AI_PERSONAS_BROWSER_MAX_CONCURRENCY").ok();
    parse_browser_max_concurrency(raw.as_deref())
}

pub fn default_browser_circuit_breaker_secs() -> u64 {
    std::env::var("AI_PERSONAS_BROWSER_CIRCUIT_BREAKER_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_BROWSER_CIRCUIT_BREAKER_SECS)
        .clamp(
            crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS,
            SEVERE_BROWSER_CIRCUIT_BREAKER_SECS,
        )
}

fn browser_circuit_breaker_min_secs(reason: &str) -> u64 {
    if is_browser_unusual_traffic_error(reason)
        || crate::fabric::detect_abuse_or_tos_signal(None, reason).is_some()
    {
        crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS
    } else {
        60
    }
}

/// Returns `true` strictly when a Browser ACP breaker/cooldown reason describes a routine
/// interactive Google sign-in flow (e.g. `ServiceLogin`, `GlifWebSignIn`, `v3/signin/identifier`,
/// `v3/signin/challenge/pwd`, `AccountChooser`, `signed out`, `session expired`, `awaiting google sign-in`)
/// with ZERO genuine abuse, CAPTCHA, rate-limit, or account-lock/suspension signals.
/// Routine sign-in pauses still halt automated dispatch while signed out, never touch
/// `accounts.google.com`, and may auto-recover once a live Gemini tab confirms `signed_in_ready`.
pub fn is_routine_signin_breaker_reason(text: &str) -> bool {
    let clean = text.trim();
    if clean.is_empty() {
        return false;
    }
    if crate::fabric::detect_abuse_or_tos_signal(None, clean).is_some() {
        return false;
    }
    let low = clean.to_ascii_lowercase();
    let has_hard_abuse_or_lock = low.contains("/sorry")
        || low.contains("recaptcha")
        || low.contains("hcaptcha")
        || low.contains("captcha")
        || low.contains("turnstile")
        || low.contains("unusual traffic")
        || low.contains("unusual activity")
        || low.contains("too many requests")
        || low.contains("http 429")
        || low.contains("status 429")
        || low.contains("rate limit")
        || low.contains("rate-limit")
        || low.contains("quota")
        || low.contains("usage limit")
        || low.contains("g.co/verifyaccount")
        || low.contains("disabled")
        || low.contains("locked")
        || low.contains("suspended")
        || low.contains("restricted")
        || low.contains("terminated")
        || low.contains("banned")
        || low.contains("rejected")
        || low.contains("denied")
        || low.contains("verify your identity")
        || low.contains("verify identity")
        || low.contains("verify your account")
        || low.contains("verify it's you")
        || low.contains("verify it is you")
        || low.contains("verify you are human")
        || low.contains("verify you're human")
        || low.contains("human verification")
        || low.contains("are you a robot")
        || low.contains("security check")
        || low.contains("automated queries")
        || low.contains("automated requests")
        || low.contains("automated traffic")
        || low.contains("automated access")
        || low.contains("suspicious activity")
        || low.contains("policy violation")
        || low.contains("terms of service")
        || low.contains("tos violation")
        || low.contains("abuse detected")
        || low.contains("bot detected")
        || low.contains("anti-bot")
        || low.contains("challenge/recaptcha")
        || low.contains("challenge/az")
        || low.contains("challenge/iap")
        || low.contains("challenge/ipp")
        || low.contains("challenge/kpe")
        || low.contains("challenge/bc");
    if has_hard_abuse_or_lock {
        return false;
    }

    low.contains("accounts.google.com/v3/signin")
        || low.contains("accounts.google.com/servicelogin")
        || low.contains("accounts.google.com/interactivelogin")
        || low.contains("accounts.google.com/accountchooser")
        || low.contains("accounts.google.com/signin")
        || low.contains("sign-in required")
        || low.contains("sign in required")
        || low.contains("signed out")
        || low.contains("sign-out")
        || low.contains("sign out")
        || low.contains("session expired")
        || low.contains("session has expired")
        || low.contains("login required")
        || low.contains("please sign in")
        || low.contains("awaiting google sign-in")
        || low.contains("awaiting google sign in")
}

pub fn is_severe_browser_safety_error(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("account suspended")
        || low.contains("account disabled")
        || low.contains("account locked")
        || low.contains("account restricted")
        || low.contains("account has been disabled")
        || low.contains("account has been suspended")
        || low.contains("account terminated")
        || low.contains("account banned")
        || low.contains("policy violation")
        || low.contains("terms of service")
        || low.contains("tos violation")
        || low.contains("automated queries")
        || low.contains("abuse detected")
        || low.contains("suspicious activity")
        || low.contains("signed out")
        || low.contains("sign-out")
        || low.contains("sign out")
        || low.contains("sign-in required")
        || low.contains("sign in required")
        || low.contains("login required")
        || low.contains("session expired")
        || low.contains("accounts.google.com")
}

pub fn is_browser_unusual_traffic_error(text: &str) -> bool {
    if is_severe_browser_safety_error(text)
        || crate::fabric::detect_abuse_or_tos_signal(None, text).is_some()
    {
        return true;
    }
    let low = text.to_ascii_lowercase();
    low.contains("unusual traffic")
        || low.contains("verify you")
        || low.contains("human verification")
        || low.contains("are you a robot")
        || low.contains("/sorry")
        || low.contains("recaptcha")
        || low.contains("hcaptcha")
        || low.contains("captcha")
        || low.contains("too many requests")
        || low.contains("http 429")
        || low.contains("status 429")
        || low.contains("rate limit")
        || low.contains("rate-limit")
        || low.contains("quota exceeded")
        || low.contains("usage limit")
        || low.contains("automated queries")
}

pub fn browser_bridge_generation() -> u64 {
    BROWSER_BRIDGE_GEN.load(Ordering::Acquire)
}

fn bump_browser_bridge_generation() {
    BROWSER_BRIDGE_GEN.fetch_add(1, Ordering::Release);
}

fn browser_bridge_status_path(canonical_root: &Path) -> PathBuf {
    canonical_root
        .join(".agents")
        .join("browser_bridge_status.json")
}

fn read_persisted_browser_bridge_status(canonical_root: &Path) -> Option<BrowserBridgeStatus> {
    let raw = std::fs::read(browser_bridge_status_path(canonical_root)).ok()?;
    serde_json::from_slice::<BrowserBridgeStatus>(&raw).ok()
}

fn persist_browser_bridge_status(canonical_root: &Path, status: &BrowserBridgeStatus) {
    let _persist_guard = BROWSER_BRIDGE_PERSIST_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let agents_dir = canonical_root.join(".agents");
    if std::fs::create_dir_all(&agents_dir).is_err() {
        return;
    }
    let mut to_write = status.clone();
    if let Some(disk) = read_persisted_browser_bridge_status(canonical_root) {
        // Prevent an out-of-order stale snapshot from resurrecting a breaker cleared on disk.
        if disk.circuit_breaker_cleared_at_unix > to_write.circuit_breaker_cleared_at_unix
            && disk.circuit_breaker_until_unix == 0
        {
            to_write.circuit_breaker_until_unix = 0;
            to_write.circuit_breaker_reason = None;
            to_write.circuit_breaker_cleared_at_unix = disk.circuit_breaker_cleared_at_unix;
        }
    }
    let path = browser_bridge_status_path(canonical_root);
    let Ok(serialized) = serde_json::to_string_pretty(&to_write) else {
        return;
    };
    let contents = format!("{serialized}\n");
    let mut persisted = false;
    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&agents_dir) {
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(contents.as_bytes()).is_ok()
            && tmp.flush().is_ok()
            && tmp.persist(&path).is_ok()
        {
            persisted = true;
        }
    }
    if !persisted && std::fs::write(&path, contents.as_bytes()).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

fn hydrate_browser_bridge_runtime(rt: &mut BrowserBridgeRuntime, key: &Path) {
    if let Some(disk) = read_persisted_browser_bridge_status(key) {
        if !rt.hydrated {
            rt.status = disk;
        } else {
            if disk.last_heartbeat_unix > rt.status.last_heartbeat_unix {
                rt.status.bridge_id = disk.bridge_id;
                rt.status.browser = disk.browser;
                rt.status.extension_version = disk.extension_version;
                rt.status.active_gemini_tabs = disk.active_gemini_tabs;
                rt.status.detected_model = disk.detected_model;
                if disk.detected_plan.is_some() {
                    rt.status.detected_plan = disk.detected_plan;
                }
                rt.status.last_heartbeat_unix = disk.last_heartbeat_unix;
                rt.status.active_sessions = disk.active_sessions;
            } else if rt.status.detected_plan.is_none() && disk.detected_plan.is_some() {
                rt.status.detected_plan = disk.detected_plan;
            }
            if disk.circuit_breaker_cleared_at_unix > rt.status.circuit_breaker_cleared_at_unix
                && disk.circuit_breaker_until_unix == 0
            {
                rt.status.circuit_breaker_until_unix = 0;
                rt.status.circuit_breaker_reason = None;
                rt.status.circuit_breaker_cleared_at_unix = disk.circuit_breaker_cleared_at_unix;
            } else if rt.status.circuit_breaker_cleared_at_unix
                > disk.circuit_breaker_cleared_at_unix
                && rt.status.circuit_breaker_until_unix == 0
            {
                // Preserve operator-cleared in-memory state against stale disk state.
            } else if disk.circuit_breaker_until_unix > rt.status.circuit_breaker_until_unix {
                rt.status.circuit_breaker_until_unix = disk.circuit_breaker_until_unix;
                rt.status.circuit_breaker_reason = disk.circuit_breaker_reason;
                rt.status.circuit_breaker_cleared_at_unix = rt
                    .status
                    .circuit_breaker_cleared_at_unix
                    .max(disk.circuit_breaker_cleared_at_unix);
            } else {
                rt.status.circuit_breaker_cleared_at_unix = rt
                    .status
                    .circuit_breaker_cleared_at_unix
                    .max(disk.circuit_breaker_cleared_at_unix);
            }
            rt.status.last_browser_task_unix =
                rt.status.last_browser_task_unix.max(disk.last_browser_task_unix);
        }
    }
    rt.hydrated = true;
}

fn fabric_browser_circuit_breaker_overlay(
    now_unix: u64,
) -> (Option<(i64, String)>, Option<i64>) {
    let Ok(reg) = crate::fabric::FabricRegistry::open_default() else {
        return (None, None);
    };
    if let Ok(Some(cb)) = reg.active_surface_circuit_breaker("gemini_web_tasks", now_unix) {
        let effective_until = if cb.requires_manual_reset && cb.reset_at_unix <= now_unix {
            now_unix.saturating_add(60)
        } else {
            cb.reset_at_unix
        };
        return (
            Some((effective_until.min(i64::MAX as u64) as i64, cb.reason)),
            None,
        );
    }
    let cleared_at = reg
        .browser_budget_snapshot(now_unix)
        .ok()
        .and_then(|snap| snap.breaker_cleared_at_unix)
        .map(|u| u.min(i64::MAX as u64) as i64);
    (None, cleared_at)
}

fn browser_budget_status_json(status: Option<&BrowserBridgeStatus>) -> Value {
    let now_u = crate::fabric::now_unix_secs();
    let now_s = crate::neural::now();
    let status_cb_until = status
        .filter(|st| st.circuit_breaker_until_unix > now_s)
        .map(|st| st.circuit_breaker_until_unix as u64);
    let status_cb_reason = if status_cb_until.is_some() {
        status
            .and_then(|st| st.circuit_breaker_reason.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    } else {
        None
    };
    let status_cb_cleared_at = status
        .filter(|st| st.circuit_breaker_cleared_at_unix > 0)
        .map(|st| st.circuit_breaker_cleared_at_unix as u64);

    if let Some(snap) = crate::fabric::FabricRegistry::open_default()
        .ok()
        .and_then(|reg| reg.browser_budget_snapshot(now_u).ok())
    {
        let breaker_until_unix = match (snap.breaker_until_unix, status_cb_until) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let breaker_reason = if breaker_until_unix.is_some() {
            snap.breaker_reason
                .filter(|s| !s.trim().is_empty())
                .or(status_cb_reason)
        } else {
            None
        };
        let breaker_cleared_at_unix = if breaker_until_unix.is_some() {
            snap.breaker_cleared_at_unix
        } else {
            match (snap.breaker_cleared_at_unix, status_cb_cleared_at) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            }
        };
        let next_allowed_unix = match (snap.next_allowed_unix, breaker_until_unix) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        return json!({
            "hourly_used": snap.hourly_used,
            "hourly_cap": snap.hourly_cap,
            "daily_used": snap.daily_used,
            "daily_cap": snap.daily_cap,
            "min_spacing_secs": snap.min_spacing_secs,
            "plan_tier": snap.plan_tier,
            "preset": snap.preset,
            "effective_preset": snap.effective_preset,
            "next_allowed_unix": next_allowed_unix,
            "next_budget_slot_unix": snap.next_budget_slot_unix,
            "breaker_until_unix": breaker_until_unix,
            "breaker_reason": breaker_reason,
            "breaker_cleared_at_unix": breaker_cleared_at_unix,
        });
    }

    let min_spacing_secs = workcell::browser_inter_task_cooldown_secs_in(None);
    let plan_tier = status
        .and_then(|st| st.detected_plan.as_deref())
        .and_then(normalize_detected_browser_plan)
        .map(|p| match p {
            "ultra" => "ultra",
            "pro" | "advanced" => "pro",
            _ => "standard",
        })
        .unwrap_or("standard");
    let local_spacing_until = status
        .filter(|st| st.last_browser_task_unix > 0 && min_spacing_secs > 0)
        .map(|st| (st.last_browser_task_unix as u64).saturating_add(min_spacing_secs))
        .filter(|&u| u > now_u);
    let next_allowed_unix = match (local_spacing_until, status_cb_until) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let breaker_cleared_at_unix = if status_cb_until.is_some() {
        None
    } else {
        status_cb_cleared_at
    };
    json!({
        "hourly_used": 0u32,
        "hourly_cap": 6u32,
        "daily_used": 0u32,
        "daily_cap": 20u32,
        "min_spacing_secs": min_spacing_secs,
        "plan_tier": plan_tier,
        "preset": "conservative",
        "effective_preset": "conservative",
        "next_allowed_unix": next_allowed_unix,
        "next_budget_slot_unix": Value::Null,
        "breaker_until_unix": status_cb_until,
        "breaker_reason": status_cb_reason,
        "breaker_cleared_at_unix": breaker_cleared_at_unix,
    })
}

fn fabric_routing_and_budget_policy() -> (Option<String>, Option<String>) {
    let Ok(reg) = crate::fabric::FabricRegistry::open_default() else {
        return (None, None);
    };
    let routing_strategy = reg
        .get_routing_strategy()
        .ok()
        .map(|s| s.as_str().to_owned());
    let budget_preset = reg
        .get_browser_budget_preset()
        .ok()
        .map(|p| p.as_str().to_owned());
    (routing_strategy, budget_preset)
}

pub fn trigger_browser_circuit_breaker(
    workspace_root: &Path,
    cooldown_secs: u64,
    reason: &str,
) -> i64 {
    let key = canonical_workspace_key(workspace_root);
    let now_s = crate::neural::now();
    let clean_reason = reason.trim();
    let reason_owned = if clean_reason.is_empty() {
        DEFAULT_BROWSER_CIRCUIT_BREAKER_REASON.to_owned()
    } else {
        clean_reason.to_owned()
    };
    let is_routine_signin = is_routine_signin_breaker_reason(&reason_owned);
    let is_abuse = !is_routine_signin
        && (is_browser_unusual_traffic_error(&reason_owned)
            || crate::fabric::detect_abuse_or_tos_signal(None, &reason_owned).is_some());
    let min_secs = if is_abuse {
        crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS
    } else {
        60
    };
    let clamped_secs = cooldown_secs.clamp(min_secs, SEVERE_BROWSER_CIRCUIT_BREAKER_SECS);
    let mut until_unix = now_s.saturating_add(clamped_secs as i64);

    if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
        if is_abuse {
            if let Ok(cb) =
                reg.record_surface_abuse_breaker("gemini_web_tasks", None, &reason_owned)
            {
                let fabric_until = cb.reset_at_unix.min(i64::MAX as u64) as i64;
                until_unix = until_unix.max(fabric_until);
            }
        } else if let Ok(reset_at) = reg.record_surface_rate_limit(
            "gemini_web_tasks",
            None,
            Some(clamped_secs),
            &reason_owned,
        ) {
            let fabric_until = reset_at.min(i64::MAX as u64) as i64;
            until_unix = until_unix.max(fabric_until);
        }
    }

    let map = BROWSER_BRIDGE_STATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let snapshot = {
        let Ok(mut guard) = map.lock() else {
            return until_unix;
        };
        let rt = guard.entry(key.clone()).or_default();
        hydrate_browser_bridge_runtime(rt, &key);
        rt.status.circuit_breaker_until_unix =
            rt.status.circuit_breaker_until_unix.max(until_unix);
        rt.status.circuit_breaker_reason = Some(reason_owned);
        rt.last_persisted_unix = now_s;
        rt.status.clone()
    };
    persist_browser_bridge_status(&key, &snapshot);
    bump_browser_bridge_generation();
    crate::neural::live::notify_studio_wakeup(workspace_root);
    snapshot.circuit_breaker_until_unix
}

pub fn clear_browser_circuit_breaker(workspace_root: &Path) {
    let key = canonical_workspace_key(workspace_root);
    let now_s = crate::neural::now();
    if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
        let _ = reg.clear_surface_circuit_breaker("gemini_web_tasks");
    }
    let map = BROWSER_BRIDGE_STATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let snapshot = {
        let Ok(mut guard) = map.lock() else {
            return;
        };
        let rt = guard.entry(key.clone()).or_default();
        hydrate_browser_bridge_runtime(rt, &key);
        rt.status.circuit_breaker_until_unix = 0;
        rt.status.circuit_breaker_reason = None;
        rt.status.circuit_breaker_cleared_at_unix = now_s;
        rt.last_persisted_unix = now_s;
        rt.status.clone()
    };
    persist_browser_bridge_status(&key, &snapshot);
    bump_browser_bridge_generation();
    crate::neural::live::notify_studio_wakeup(workspace_root);
}

pub fn browser_circuit_breaker_state(workspace_root: &Path) -> Option<(i64, String)> {
    let st = browser_bridge_status(workspace_root);
    if st.circuit_breaker_until_unix > crate::neural::now() {
        let reason = st
            .circuit_breaker_reason
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BROWSER_CIRCUIT_BREAKER_REASON.to_owned());
        Some((st.circuit_breaker_until_unix, reason))
    } else {
        None
    }
}

pub fn record_browser_task_activity(workspace_root: &Path) {
    let key = canonical_workspace_key(workspace_root);
    let now_s = crate::neural::now();
    let map = BROWSER_BRIDGE_STATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let snapshot = {
        let Ok(mut guard) = map.lock() else {
            return;
        };
        let rt = guard.entry(key.clone()).or_default();
        hydrate_browser_bridge_runtime(rt, &key);
        rt.status.last_browser_task_unix = now_s;
        rt.status.clone()
    };
    persist_browser_bridge_status(&key, &snapshot);
}

pub fn browser_cooldown_remaining_secs(workspace_root: &Path, cooldown_secs: u64) -> u64 {
    if cooldown_secs == 0 {
        return 0;
    }
    let last = browser_bridge_status(workspace_root).last_browser_task_unix;
    if last <= 0 {
        return 0;
    }
    let now_s = crate::neural::now();
    let until = last.saturating_add(cooldown_secs.min(i64::MAX as u64) as i64);
    if now_s < until {
        (until - now_s) as u64
    } else {
        0
    }
}

fn touch_browser_bridge_activity(workspace_root: &Path, detected_model: Option<&str>) {
    touch_browser_bridge_activity_with_plan(workspace_root, detected_model, None);
}

fn touch_browser_bridge_activity_with_plan(
    workspace_root: &Path,
    detected_model: Option<&str>,
    detected_plan: Option<&str>,
) {
    let key = canonical_workspace_key(workspace_root);
    let now_s = crate::neural::now();
    let explicit_plan = detected_plan.and_then(normalize_detected_browser_plan);
    let clean_model = detected_model.map(str::trim).filter(|s| !s.is_empty());
    let map = BROWSER_BRIDGE_STATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let (meaningful_change, snapshot_to_persist, plan_to_record) = {
        let Ok(mut guard) = map.lock() else {
            return;
        };
        let rt = guard.entry(key.clone()).or_default();
        hydrate_browser_bridge_runtime(rt, &key);
        let prev_connected = rt.status.connected;
        let prev_hb = rt.status.last_heartbeat_unix;
        let prev_model = rt.status.detected_model.clone();
        let plan_changed = sync_browser_detected_plan(&mut rt.status, explicit_plan, clean_model);
        let model_changed = rt.status.detected_model != prev_model;
        rt.status.connected = true;
        rt.status.last_heartbeat_unix = prev_hb.max(now_s);
        let changed = !prev_connected || model_changed || plan_changed;
        let persist = changed || now_s.saturating_sub(rt.last_persisted_unix) >= 10;
        let snap = if persist {
            rt.last_persisted_unix = now_s;
            Some(rt.status.clone())
        } else {
            None
        };
        let sync_fabric_plan =
            rt.status.detected_plan.is_some() && (plan_changed || explicit_plan.is_some());
        let plan_for_fabric = if sync_fabric_plan {
            rt.status.detected_plan.clone()
        } else {
            None
        };
        (changed, snap, plan_for_fabric)
    };
    if let Some(plan) = plan_to_record {
        if let Some(tier) = browser_plan_tier_from_detected(&plan) {
            if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
                let _ = reg.record_detected_browser_plan(tier);
            }
        }
    }
    if let Some(status) = snapshot_to_persist {
        persist_browser_bridge_status(&key, &status);
    }
    if meaningful_change {
        bump_browser_bridge_generation();
        crate::neural::live::notify_studio_wakeup(workspace_root);
    }
}

pub fn browser_bridge_status(workspace_root: &Path) -> BrowserBridgeStatus {
    let key = canonical_workspace_key(workspace_root);
    let now_s = crate::neural::now();
    let now_u = crate::fabric::now_unix_secs();
    let in_mem = BROWSER_BRIDGE_STATES
        .get()
        .and_then(|map| map.lock().ok())
        .and_then(|guard| guard.get(&key).map(|rt| rt.status.clone()));
    let on_disk = read_persisted_browser_bridge_status(&key);

    let mut out = match (in_mem, on_disk) {
        (Some(mem), Some(disk)) => {
            let mut merged = if disk.last_heartbeat_unix > mem.last_heartbeat_unix {
                disk.clone()
            } else {
                mem.clone()
            };
            if merged.detected_plan.is_none() {
                merged.detected_plan = mem.detected_plan.clone().or(disk.detected_plan.clone());
            }
            if disk.circuit_breaker_cleared_at_unix > mem.circuit_breaker_cleared_at_unix
                && disk.circuit_breaker_until_unix == 0
            {
                merged.circuit_breaker_until_unix = 0;
                merged.circuit_breaker_reason = None;
                merged.circuit_breaker_cleared_at_unix = disk.circuit_breaker_cleared_at_unix;
            } else if mem.circuit_breaker_cleared_at_unix > disk.circuit_breaker_cleared_at_unix
                && mem.circuit_breaker_until_unix == 0
            {
                merged.circuit_breaker_until_unix = 0;
                merged.circuit_breaker_reason = None;
                merged.circuit_breaker_cleared_at_unix = mem.circuit_breaker_cleared_at_unix;
            } else {
                if disk.circuit_breaker_until_unix > merged.circuit_breaker_until_unix {
                    merged.circuit_breaker_until_unix = disk.circuit_breaker_until_unix;
                    merged.circuit_breaker_reason = disk.circuit_breaker_reason.clone();
                }
                if mem.circuit_breaker_until_unix > merged.circuit_breaker_until_unix {
                    merged.circuit_breaker_until_unix = mem.circuit_breaker_until_unix;
                    merged.circuit_breaker_reason = mem.circuit_breaker_reason.clone();
                }
                merged.circuit_breaker_cleared_at_unix = mem
                    .circuit_breaker_cleared_at_unix
                    .max(disk.circuit_breaker_cleared_at_unix);
            }
            merged.last_browser_task_unix =
                mem.last_browser_task_unix.max(disk.last_browser_task_unix);
            merged
        }
        (Some(mem), None) => mem,
        (None, Some(disk)) => disk,
        (None, None) => BrowserBridgeStatus::default(),
    };
    let (fabric_cb, fabric_cleared_at) = fabric_browser_circuit_breaker_overlay(now_u);
    if let Some((fabric_until, fabric_reason)) = fabric_cb {
        if fabric_until > out.circuit_breaker_until_unix {
            out.circuit_breaker_until_unix = fabric_until;
            if !fabric_reason.trim().is_empty() {
                out.circuit_breaker_reason = Some(fabric_reason);
            }
        } else if out.circuit_breaker_until_unix > now_s
            && out.circuit_breaker_reason.is_none()
            && !fabric_reason.trim().is_empty()
        {
            out.circuit_breaker_reason = Some(fabric_reason);
        }
    }
    if let Some(cleared) = fabric_cleared_at {
        out.circuit_breaker_cleared_at_unix =
            out.circuit_breaker_cleared_at_unix.max(cleared);
    }
    out.connected = out.last_heartbeat_unix > 0
        && now_s.saturating_sub(out.last_heartbeat_unix) <= BROWSER_BRIDGE_TTL_SECS;
    if !out.connected {
        out.active_sessions.clear();
        out.active_gemini_tabs = 0;
    }
    if out.circuit_breaker_until_unix <= now_s {
        out.circuit_breaker_until_unix = 0;
        out.circuit_breaker_reason = None;
    }
    out
}

pub fn is_browser_bridge_connected(workspace_root: &Path) -> bool {
    browser_bridge_status(workspace_root).connected
}

/// Cross-process live Browser-ACP Bridge status for `workspace_root`.
/// Returns `browser_bridge_status(workspace_root)` immediately if connected; otherwise probes
/// any live loopback gateway discovered for `workspace_root` (`GET /workcell/api/bridge/status`).
pub fn browser_bridge_status_live(workspace_root: &Path) -> BrowserBridgeStatus {
    let local = browser_bridge_status(workspace_root);
    if local.connected {
        return local;
    }
    if let Some(ep) = discover_live_workspace_gateway(workspace_root) {
        if let Some((200, body)) = stdlib_loopback_http_get(
            "127.0.0.1",
            ep.port,
            "/workcell/api/bridge/status",
            "",
            Duration::from_millis(150),
        ) {
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                if let Some(bridge_val) = val.get("bridge") {
                    if let Ok(remote) =
                        serde_json::from_value::<BrowserBridgeStatus>(bridge_val.clone())
                    {
                        return remote;
                    }
                }
            }
        }
    }
    local
}

fn consider_connected_bridge_candidate(
    best: &mut Option<BrowserBridgeStatus>,
    candidate: BrowserBridgeStatus,
) {
    if !candidate.connected {
        return;
    }
    let replace = match best {
        None => true,
        Some(cur) => {
            let cand_rank = (
                candidate.is_extension_outdated(),
                candidate.last_heartbeat_unix,
            );
            let cur_rank = (cur.is_extension_outdated(), cur.last_heartbeat_unix);
            cand_rank > cur_rank
        }
    };
    if replace {
        *best = Some(candidate);
    }
}

/// Probe local state, in-process bridge state, `<cwd>/.agents/browser_bridge_status.json`,
/// and the specified loopback `ports` (`GET /workcell/api/bridge/status`, 80ms timeout per port)
/// to return the best connected `BrowserBridgeStatus` (preferring outdated extensions so
/// operators are warned, then the latest `last_heartbeat_unix`).
pub fn probe_browser_bridge_status_on_ports(
    workspace_root: Option<&Path>,
    ports: &[u16],
) -> Option<BrowserBridgeStatus> {
    let mut best: Option<BrowserBridgeStatus> = None;

    if let Some(root) = workspace_root {
        consider_connected_bridge_candidate(&mut best, browser_bridge_status(root));
    }
    consider_connected_bridge_candidate(&mut best, any_browser_bridge_status());

    if let Ok(cwd) = std::env::current_dir() {
        let cwd_key = canonical_workspace_key(&cwd);
        let already_checked =
            workspace_root.is_some_and(|root| canonical_workspace_key(root) == cwd_key);
        if !already_checked && browser_bridge_status_path(&cwd_key).is_file() {
            consider_connected_bridge_candidate(&mut best, browser_bridge_status(&cwd));
        }
    }

    let mut probed_ports = Vec::with_capacity(ports.len());
    for &port in ports {
        if port == 0 || probed_ports.contains(&port) {
            continue;
        }
        probed_ports.push(port);
        if let Some((200, body)) = stdlib_loopback_http_get(
            "127.0.0.1",
            port,
            "/workcell/api/bridge/status",
            "",
            Duration::from_millis(80),
        ) {
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                if let Some(bridge_val) = val.get("bridge") {
                    if let Ok(mut remote) =
                        serde_json::from_value::<BrowserBridgeStatus>(bridge_val.clone())
                    {
                        let now_s = crate::neural::now();
                        if remote.last_heartbeat_unix > 0
                            && now_s.saturating_sub(remote.last_heartbeat_unix)
                                > BROWSER_BRIDGE_TTL_SECS
                        {
                            remote.connected = false;
                        }
                        consider_connected_bridge_candidate(&mut best, remote);
                    }
                }
            }
        }
    }

    best
}

/// Probe local state and the default embedded MCP gateway loopback port pool
/// (`EMBEDDED_MCP_PORT_POOL_START..=EMBEDDED_MCP_PORT_POOL_END`) for a live Browser-ACP bridge.
pub fn probe_live_browser_bridge_status(
    workspace_root: Option<&Path>,
) -> Option<BrowserBridgeStatus> {
    let mut ports: Vec<u16> = Vec::with_capacity(
        usize::from(EMBEDDED_MCP_PORT_POOL_END - EMBEDDED_MCP_PORT_POOL_START) + 3,
    );
    if let Some(root) = workspace_root {
        let key = canonical_workspace_key(root);
        if let Some(meta_port) = read_gateway_meta_port(&key) {
            ports.push(meta_port);
        }
        if let Some(cfg_port) = read_mcp_config_port(&key) {
            if !ports.contains(&cfg_port) {
                ports.push(cfg_port);
            }
        }
    }
    for port in EMBEDDED_MCP_PORT_POOL_START..=EMBEDDED_MCP_PORT_POOL_END {
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    probe_browser_bridge_status_on_ports(workspace_root, &ports)
}

pub fn check_browser_bridge_connected(workspace_root: &Path, mcp_url: Option<&str>) -> bool {
    if browser_bridge_status(workspace_root).connected {
        return true;
    }
    let Some(raw_url) = mcp_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let bare_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if !(bare_host == "127.0.0.1"
        || bare_host == "::1"
        || bare_host.eq_ignore_ascii_case("localhost"))
    {
        return false;
    }
    let Some(port) = parsed.port() else {
        return false;
    };
    if let Some((200, body)) = stdlib_loopback_http_get(
        bare_host,
        port,
        "/workcell/api/bridge/status",
        "",
        Duration::from_millis(150),
    ) {
        if let Ok(val) = serde_json::from_str::<Value>(&body) {
            return val
                .pointer("/bridge/connected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }
    }
    false
}

/// Returns the most recently active Browser-ACP Bridge status across any workspace gateway in this process.
pub fn any_browser_bridge_status() -> BrowserBridgeStatus {
    let now_s = crate::neural::now();
    let now_u = crate::fabric::now_unix_secs();
    let mut out = BROWSER_BRIDGE_STATES
        .get()
        .and_then(|map| map.lock().ok())
        .and_then(|guard| {
            guard
                .values()
                .max_by_key(|rt| rt.status.last_heartbeat_unix)
                .map(|rt| rt.status.clone())
        })
        .unwrap_or_default();
    let (fabric_cb, fabric_cleared_at) = fabric_browser_circuit_breaker_overlay(now_u);
    if let Some((fabric_until, fabric_reason)) = fabric_cb {
        if fabric_until > out.circuit_breaker_until_unix {
            out.circuit_breaker_until_unix = fabric_until;
            if !fabric_reason.trim().is_empty() {
                out.circuit_breaker_reason = Some(fabric_reason);
            }
        }
    }
    if let Some(cleared) = fabric_cleared_at {
        out.circuit_breaker_cleared_at_unix =
            out.circuit_breaker_cleared_at_unix.max(cleared);
    }
    out.connected = out.last_heartbeat_unix > 0
        && now_s.saturating_sub(out.last_heartbeat_unix) <= BROWSER_BRIDGE_TTL_SECS;
    if !out.connected {
        out.active_sessions.clear();
        out.active_gemini_tabs = 0;
    }
    if out.circuit_breaker_until_unix <= now_s {
        out.circuit_breaker_until_unix = 0;
        out.circuit_breaker_reason = None;
    }
    out
}

fn active_browser_claim_owner(workspace_root: &Path, task_id: &str) -> Option<String> {
    let tid = task_id.trim();
    if tid.is_empty() {
        return None;
    }
    let key = canonical_workspace_key(workspace_root);
    let now_s = crate::neural::now();
    let map = BROWSER_BRIDGE_STATES.get()?;
    let mut guard = map.lock().ok()?;
    let rt = guard.get_mut(&key)?;
    rt.active_claims
        .retain(|_, claim| now_s.saturating_sub(claim.claimed_at_unix) <= ACTIVE_BROWSER_CLAIM_TTL_SECS);
    rt.active_claims.get(tid).map(|c| c.claimant_id.clone())
}

fn set_active_browser_claim(workspace_root: &Path, task_id: &str, claimant_id: &str) {
    let tid = task_id.trim();
    let cid = claimant_id.trim();
    if tid.is_empty() || cid.is_empty() {
        return;
    }
    let key = canonical_workspace_key(workspace_root);
    let map = BROWSER_BRIDGE_STATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(mut guard) = map.lock() {
        let rt = guard.entry(key).or_default();
        rt.clear_recent_tombstone(tid);
        rt.active_claims.insert(
            tid.to_owned(),
            ActiveBrowserClaim {
                claimant_id: cid.to_owned(),
                claimed_at_unix: crate::neural::now(),
            },
        );
    }
}

fn clear_active_browser_claim(workspace_root: &Path, task_id: &str) {
    let tid = task_id.trim();
    if tid.is_empty() {
        return;
    }
    let key = canonical_workspace_key(workspace_root);
    if let Some(map) = BROWSER_BRIDGE_STATES.get() {
        if let Ok(mut guard) = map.lock() {
            if let Some(rt) = guard.get_mut(&key) {
                rt.clear_recent_tombstone(tid);
                rt.active_claims.remove(tid);
            }
        }
    }
}

pub(crate) fn clear_browser_task_runtime_state(workspace_root: &Path, task_id: &str) {
    let tid = task_id.trim();
    if tid.is_empty() {
        return;
    }
    let key = canonical_workspace_key(workspace_root);
    let map = BROWSER_BRIDGE_STATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let snapshot_to_persist = {
        let Ok(mut guard) = map.lock() else {
            return;
        };
        let rt = guard.entry(key.clone()).or_default();
        hydrate_browser_bridge_runtime(rt, &key);
        rt.active_claims.remove(tid);
        rt.mark_task_cleared(tid);
        let before = rt.status.active_sessions.len();
        rt.status
            .active_sessions
            .retain(|s| s.task_id.trim() != tid);
        if rt.status.active_sessions.len() != before {
            Some(rt.status.clone())
        } else {
            None
        }
    };
    if let Some(status) = snapshot_to_persist {
        bump_browser_bridge_generation();
        persist_browser_bridge_status(&key, &status);
        crate::neural::live::notify_studio_wakeup(workspace_root);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn record_browser_acp_event(
    workspace_root: &Path,
    task_id: &str,
    session_update: &str,
    text: Option<String>,
    model_id: Option<String>,
    model_name: Option<String>,
    tool_name: Option<String>,
    status: Option<String>,
    payload: Option<Value>,
) -> u64 {
    let key = canonical_workspace_key(workspace_root);
    let map = BROWSER_BRIDGE_STATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let (seq, snapshot_to_persist) = {
        let Ok(mut guard) = map.lock() else {
            return 0;
        };
        let rt = guard.entry(key.clone()).or_default();
        rt.next_seq = rt.next_seq.saturating_add(1);
        let seq = rt.next_seq;
        let truncated_text = text.map(|s| {
            if s.chars().count() > MAX_BROWSER_ACP_EVENT_TEXT_CHARS {
                let mut out: String = s
                    .chars()
                    .take(MAX_BROWSER_ACP_EVENT_TEXT_CHARS.saturating_sub(1))
                    .collect();
                out.push('…');
                out
            } else {
                s
            }
        });
        rt.events.push_back(AcpBrowserEvent {
            seq,
            ts_ms: now_epoch_ms(),
            task_id: task_id.to_owned(),
            session_update: session_update.to_owned(),
            text: truncated_text,
            model_id,
            model_name,
            tool_name,
            status,
            payload,
        });
        while rt.events.len() > MAX_BROWSER_ACP_EVENTS {
            rt.events.pop_front();
        }
        let mut persist = None;
        let tid = task_id.trim();
        if !tid.is_empty()
            && matches!(
                session_update,
                "task_completed" | "task_failed" | "task_cancelled"
            )
        {
            hydrate_browser_bridge_runtime(rt, &key);
            rt.active_claims.remove(tid);
            rt.mark_task_cleared(tid);
            let before = rt.status.active_sessions.len();
            rt.status
                .active_sessions
                .retain(|s| s.task_id.trim() != tid);
            if rt.status.active_sessions.len() != before {
                persist = Some(rt.status.clone());
            }
        }
        (seq, persist)
    };
    if let Some(status) = snapshot_to_persist {
        bump_browser_bridge_generation();
        persist_browser_bridge_status(&key, &status);
        crate::neural::live::notify_studio_wakeup(workspace_root);
    }
    seq
}

pub fn list_browser_acp_events(
    workspace_root: &Path,
    task_id: Option<&str>,
    after_seq: u64,
) -> Vec<AcpBrowserEvent> {
    let key = canonical_workspace_key(workspace_root);
    let Some(map) = BROWSER_BRIDGE_STATES.get() else {
        return Vec::new();
    };
    let Ok(guard) = map.lock() else {
        return Vec::new();
    };
    let Some(rt) = guard.get(&key) else {
        return Vec::new();
    };
    rt.events
        .iter()
        .filter(|e| e.seq > after_seq && task_id.is_none_or(|tid| e.task_id == tid))
        .cloned()
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceMcpEndpoint {
    pub port: u16,
    pub mcp_url: String,
    pub workcell_companion_url: String,
    pub oauth_authorize_url: String,
    pub lease_token: String,
    pub config_path: PathBuf,
    pub gateway_meta_path: PathBuf,
}

struct RegisteredWorkspaceGateway {
    handle: McpGatewayHandle,
    bootstrap_token: String,
}

static WORKSPACE_MCP_GATEWAYS: OnceLock<Mutex<BTreeMap<PathBuf, RegisteredWorkspaceGateway>>> =
    OnceLock::new();
static WORKSPACE_MCP_RUNTIME: OnceLock<tokio::runtime::Handle> = OnceLock::new();

fn canonical_workspace_key(workspace_root: &Path) -> PathBuf {
    std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf())
}

fn gateway_runtime_handle() -> Result<tokio::runtime::Handle, String> {
    if let Some(handle) = WORKSPACE_MCP_RUNTIME.get() {
        return Ok(handle.clone());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<tokio::runtime::Handle, String>>(1);
    std::thread::Builder::new()
        .name("ai-personas-mcp-gateway".to_owned())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Err(format!("failed to build MCP gateway runtime: {e}")));
                    return;
                }
            };
            let _ = tx.send(Ok(rt.handle().clone()));
            rt.block_on(std::future::pending::<()>());
        })
        .map_err(|e| format!("failed to spawn MCP gateway runtime thread: {e}"))?;
    let handle = rx
        .recv()
        .map_err(|_| "MCP gateway runtime thread exited during startup".to_owned())??;
    let _ = WORKSPACE_MCP_RUNTIME.set(handle);
    WORKSPACE_MCP_RUNTIME
        .get()
        .cloned()
        .ok_or_else(|| "MCP gateway runtime handle unavailable".to_owned())
}

fn endpoint_for_port(canonical_root: &Path, port: u16, token: &str) -> WorkspaceMcpEndpoint {
    let agents_dir = canonical_root.join(".agents");
    WorkspaceMcpEndpoint {
        port,
        mcp_url: format!("http://127.0.0.1:{port}/mcp"),
        workcell_companion_url: format!("http://127.0.0.1:{port}/workcell"),
        oauth_authorize_url: format!("http://127.0.0.1:{port}/oauth/authorize"),
        lease_token: token.to_owned(),
        config_path: agents_dir.join("mcp_config.json"),
        gateway_meta_path: agents_dir.join("mcp_gateway.json"),
    }
}

fn loopback_tcp_connect(host: &str, port: u16, timeout: Duration) -> Option<std::net::TcpStream> {
    if host == "127.0.0.1" {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        return std::net::TcpStream::connect_timeout(&addr, timeout).ok();
    }
    if host == "::1" {
        let addr = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
        return std::net::TcpStream::connect_timeout(&addr, timeout).ok();
    }
    if host.eq_ignore_ascii_case("localhost") {
        let v4 = SocketAddr::from(([127, 0, 0, 1], port));
        if let Ok(stream) = std::net::TcpStream::connect_timeout(&v4, timeout) {
            return Some(stream);
        }
        let v6 = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
        return std::net::TcpStream::connect_timeout(&v6, timeout).ok();
    }
    None
}

fn decode_http_chunked(wire: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < wire.len() {
        let Some(rel) = wire[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&wire[pos..pos + rel]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        pos += rel + 2;
        if len == 0 {
            break;
        }
        let end = pos.saturating_add(len).min(wire.len());
        out.extend_from_slice(&wire[pos..end]);
        pos = end.saturating_add(2).min(wire.len());
    }
    out
}

fn stdlib_loopback_http_get(
    host: &str,
    port: u16,
    path: &str,
    extra_headers: &str,
    timeout: Duration,
) -> Option<(u16, String)> {
    use std::io::{Read, Write};
    let mut stream = loopback_tcp_connect(host, port, timeout)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let host_hdr = if host == "::1" {
        format!("[::1]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nAccept: application/json\r\nConnection: close\r\n{extra_headers}\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let _ = stream.flush();

    let mut raw = Vec::with_capacity(4096);
    let mut buf = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let deadline = std::time::Instant::now() + timeout;

    while raw.len() < 256 * 1024 {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos);
                        let hdr_str = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdr_str.split("\r\n").skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                let kl = k.trim().to_ascii_lowercase();
                                if kl == "content-length" {
                                    content_length = v.trim().parse::<usize>().ok();
                                } else if kl == "transfer-encoding"
                                    && v.to_ascii_lowercase().contains("chunked")
                                {
                                    is_chunked = true;
                                }
                            }
                        }
                    }
                }
                if let (Some(h_end), Some(cl)) = (header_end, content_length) {
                    if raw.len() >= h_end + 4 + cl {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }

    let h_end = header_end?;
    let hdr_str = String::from_utf8_lossy(&raw[..h_end]);
    let status_line = hdr_str.split("\r\n").next()?;
    let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let body_slice = &raw[(h_end + 4)..];
    let body_bytes = if is_chunked {
        decode_http_chunked(body_slice)
    } else if let Some(cl) = content_length {
        body_slice[..body_slice.len().min(cl)].to_vec()
    } else {
        body_slice.to_vec()
    };
    Some((status, String::from_utf8_lossy(&body_bytes).into_owned()))
}

fn read_gateway_meta_port(canonical_root: &Path) -> Option<u16> {
    let raw = std::fs::read(canonical_root.join(".agents").join("mcp_gateway.json")).ok()?;
    let val: Value = serde_json::from_slice(&raw).ok()?;
    let port = val.get("port").and_then(Value::as_u64)?;
    u16::try_from(port).ok().filter(|&p| p > 0)
}

fn read_mcp_config_port(canonical_root: &Path) -> Option<u16> {
    let raw = std::fs::read(canonical_root.join(".agents").join("mcp_config.json")).ok()?;
    let val: Value = serde_json::from_slice(&raw).ok()?;
    let server = val.pointer("/mcpServers/ai-personas")?;
    let url_str = server
        .get("serverUrl")
        .or_else(|| server.get("url"))
        .and_then(Value::as_str)?;
    let parsed = Url::parse(url_str.trim()).ok()?;
    let host = parsed.host_str()?;
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if !(bare == "127.0.0.1" || bare == "::1" || bare.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    parsed.port().filter(|&p| p > 0)
}

fn read_existing_mcp_config_token(canonical_root: &Path, expected_port: u16) -> Option<String> {
    let raw = std::fs::read(canonical_root.join(".agents").join("mcp_config.json")).ok()?;
    let val: Value = serde_json::from_slice(&raw).ok()?;
    let server = val.pointer("/mcpServers/ai-personas")?;
    let url_str = server
        .get("serverUrl")
        .or_else(|| server.get("url"))
        .and_then(Value::as_str)?;
    let parsed = Url::parse(url_str.trim()).ok()?;
    let host = parsed.host_str()?;
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if !(bare == "127.0.0.1" || bare == "::1" || bare.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    if parsed.port() != Some(expected_port) {
        return None;
    }
    let auth = server
        .pointer("/headers/Authorization")
        .and_then(Value::as_str)?;
    let (scheme, tok) = auth.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let cleaned = tok.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// Fast Tokio-safe stdlib loopback identity probe (`GET /healthz`) verifying that the
/// gateway listening on `127.0.0.1:{port}` owns `expected_workspace_root`.
pub fn probe_workspace_mcp_gateway(
    port: u16,
    expected_workspace_root: &Path,
) -> Option<WorkspaceMcpEndpoint> {
    if port == 0 {
        return None;
    }
    let expected_key = canonical_workspace_key(expected_workspace_root);
    let (status, body) =
        stdlib_loopback_http_get("127.0.0.1", port, "/healthz", "", Duration::from_millis(150))?;
    if status != 200 {
        return None;
    }
    let val: Value = serde_json::from_str(&body).ok()?;
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let reported_root = val
        .get("workspace_root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let reported_key = canonical_workspace_key(Path::new(reported_root));
    if reported_key != expected_key {
        return None;
    }
    let token = read_existing_mcp_config_token(&expected_key, port).unwrap_or_default();
    Some(endpoint_for_port(&expected_key, port, &token))
}

/// Discover an already-running MCP gateway for `workspace_root` across this process or sibling
/// processes without modifying `.agents/mcp_config.json`.
pub fn discover_live_workspace_gateway(workspace_root: &Path) -> Option<WorkspaceMcpEndpoint> {
    let key = canonical_workspace_key(workspace_root);
    if let Some(registry) = WORKSPACE_MCP_GATEWAYS.get() {
        if let Ok(guard) = registry.lock() {
            if let Some(existing) = guard.get(&key) {
                return Some(endpoint_for_port(
                    &key,
                    existing.handle.port(),
                    &existing.bootstrap_token,
                ));
            }
        }
    }

    let mut probed = Vec::with_capacity(12);
    if let Some(meta_port) = read_gateway_meta_port(&key) {
        probed.push(meta_port);
        if let Some(ep) = probe_workspace_mcp_gateway(meta_port, &key) {
            return Some(ep);
        }
        let _ = std::fs::remove_file(key.join(".agents").join("mcp_gateway.json"));
    }
    if let Some(cfg_port) = read_mcp_config_port(&key) {
        if !probed.contains(&cfg_port) {
            probed.push(cfg_port);
            if let Some(ep) = probe_workspace_mcp_gateway(cfg_port, &key) {
                return Some(ep);
            }
        }
    }
    for port in EMBEDDED_MCP_PORT_POOL_START..=EMBEDDED_MCP_PORT_POOL_END {
        if probed.contains(&port) {
            continue;
        }
        if let Some(ep) = probe_workspace_mcp_gateway(port, &key) {
            return Some(ep);
        }
    }
    None
}

/// Fast Tokio-safe stdlib probe of a local Chrome DevTools Protocol endpoint (`http://` or `ws://`).
pub fn probe_chrome_cdp_version(cdp_url: &str) -> Option<String> {
    let trimmed = cdp_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed)
        .or_else(|_| Url::parse(&format!("http://{trimmed}")))
        .ok()?;
    let scheme = parsed.scheme();
    let host = parsed.host_str()?;
    let bare_host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if !(bare_host == "127.0.0.1"
        || bare_host == "::1"
        || bare_host.eq_ignore_ascii_case("localhost"))
    {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    let timeout = Duration::from_millis(150);

    if matches!(scheme, "http" | "ws" | "wss") {
        let http_host = if bare_host.eq_ignore_ascii_case("localhost") {
            "127.0.0.1"
        } else {
            bare_host
        };
        let resp = stdlib_loopback_http_get(http_host, port, "/json/version", "", timeout).or_else(
            || {
                (http_host != bare_host)
                    .then(|| {
                        stdlib_loopback_http_get(bare_host, port, "/json/version", "", timeout)
                    })
                    .flatten()
            },
        );
        if let Some((200, body)) = resp {
            if let Ok(val) = serde_json::from_str::<Value>(&body) {
                if let Some(browser) = val
                    .get("Browser")
                    .or_else(|| val.get("User-Agent"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(browser.to_owned());
                }
            }
        }
    }
    if matches!(scheme, "ws" | "wss") && loopback_tcp_connect(bare_host, port, timeout).is_some() {
        return Some("Chrome DevTools (WS)".to_owned());
    }
    None
}

fn write_workspace_gateway_meta(
    canonical_root: &Path,
    endpoint: &WorkspaceMcpEndpoint,
) -> Result<(), String> {
    let agents_dir = canonical_root.join(".agents");
    std::fs::create_dir_all(&agents_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", agents_dir.display()))?;
    let payload = json!({
        "port": endpoint.port,
        "pid": std::process::id(),
        "workspace_root": canonical_root.to_string_lossy(),
        "started_at_unix": crate::neural::now(),
        "mcp_url": endpoint.mcp_url,
        "workcell_companion_url": endpoint.workcell_companion_url,
        "oauth_authorize_url": endpoint.oauth_authorize_url,
    });
    let serialized = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("failed to serialize mcp_gateway.json: {e}"))?;
    let contents = format!("{serialized}\n");
    let mut persisted = false;
    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&agents_dir) {
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(contents.as_bytes()).is_ok()
            && tmp.flush().is_ok()
            && tmp.persist(&endpoint.gateway_meta_path).is_ok()
        {
            persisted = true;
        }
    }
    if !persisted {
        std::fs::write(&endpoint.gateway_meta_path, contents.as_bytes()).map_err(|e| {
            format!("failed to write `{}`: {e}", endpoint.gateway_meta_path.display())
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &endpoint.gateway_meta_path,
                std::fs::Permissions::from_mode(0o600),
            );
        }
    }
    Ok(())
}

/// Idempotently ensures a single shared embedded loopback MCP gateway is running for `workspace_root`.
pub fn ensure_workspace_mcp_gateway(workspace_root: &Path) -> Result<WorkspaceMcpEndpoint, String> {
    let key = canonical_workspace_key(workspace_root);
    if let Some(existing) = discover_live_workspace_gateway(&key) {
        return Ok(existing);
    }

    let mut public_base_url = None;
    let mut allowed_public_hosts = Vec::new();
    if let Ok(raw_pub) = std::env::var(tunnel_manager::ENV_PUBLIC_URL) {
        let trimmed = raw_pub.trim();
        if !trimmed.is_empty() {
            if let Ok(normalized) = tunnel_manager::normalize_public_https_url(trimmed) {
                if let Some(host) = tunnel_manager::extract_host(&normalized) {
                    allowed_public_hosts.push(host);
                }
                public_base_url = Some(normalized);
            }
        }
    }

    let bootstrap_token = tunnel_manager::random_oauth_token("ap_boot", 24)?;
    let cfg = McpGatewayConfig {
        workspace_root: key.clone(),
        public_base_url,
        allowed_public_hosts,
        bootstrap_bearer_token: Some(bootstrap_token.clone()),
    };

    enum SpawnOrReuse {
        Spawned(McpGatewayHandle),
        Reused(WorkspaceMcpEndpoint),
    }

    let rt_handle = gateway_runtime_handle()?;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<SpawnOrReuse, String>>(1);
    let key_for_task = key.clone();
    rt_handle.spawn(async move {
        let mut outcome: Option<Result<SpawnOrReuse, String>> = None;
        for port in EMBEDDED_MCP_PORT_POOL_START..=EMBEDDED_MCP_PORT_POOL_END {
            match spawn_mcp_gateway(port, cfg.clone()).await {
                Ok(h) => {
                    outcome = Some(Ok(SpawnOrReuse::Spawned(h)));
                    break;
                }
                Err(_) => {
                    let probe_root = key_for_task.clone();
                    if let Ok(Some(ep)) =
                        tokio::task::spawn_blocking(move || probe_workspace_mcp_gateway(port, &probe_root))
                            .await
                    {
                        outcome = Some(Ok(SpawnOrReuse::Reused(ep)));
                        break;
                    }
                }
            }
        }
        let res = match outcome {
            Some(r) => r,
            None => {
                let probe_root = key_for_task.clone();
                if let Ok(Some(ep)) =
                    tokio::task::spawn_blocking(move || discover_live_workspace_gateway(&probe_root))
                        .await
                {
                    Ok(SpawnOrReuse::Reused(ep))
                } else {
                    spawn_mcp_gateway(0, cfg)
                        .await
                        .map(SpawnOrReuse::Spawned)
                }
            }
        };
        let _ = tx.send(res);
    });
    let new_handle = match rx
        .recv()
        .map_err(|_| "MCP gateway spawn task terminated unexpectedly".to_owned())??
    {
        SpawnOrReuse::Reused(ep) => return Ok(ep),
        SpawnOrReuse::Spawned(h) => h,
    };

    let registry = WORKSPACE_MCP_GATEWAYS.get_or_init(|| Mutex::new(BTreeMap::new()));
    let mut handle_opt = Some(new_handle);
    let (active_port, active_token) = {
        let mut guard = registry
            .lock()
            .map_err(|_| "MCP gateway registry lock poisoned".to_owned())?;
        if let Some(existing) = guard.get(&key) {
            (existing.handle.port(), existing.bootstrap_token.clone())
        } else {
            let Some(h) = handle_opt.take() else {
                return Err("MCP gateway handle missing during registration".to_owned());
            };
            let p = h.port();
            guard.insert(
                key.clone(),
                RegisteredWorkspaceGateway {
                    handle: h,
                    bootstrap_token: bootstrap_token.clone(),
                },
            );
            (p, bootstrap_token)
        }
    };
    if let Some(redundant) = handle_opt {
        redundant.shutdown();
        return Ok(endpoint_for_port(&key, active_port, &active_token));
    }

    let endpoint = endpoint_for_port(&key, active_port, &active_token);
    crate::protocol::acp::write_workspace_agents_mcp_config(
        &key,
        &endpoint.mcp_url,
        &active_token,
    )?;
    write_workspace_gateway_meta(&key, &endpoint)?;
    Ok(endpoint)
}

pub fn active_workspace_mcp_url(workspace_root: &Path) -> Option<String> {
    let key = canonical_workspace_key(workspace_root);
    let registry = WORKSPACE_MCP_GATEWAYS.get()?;
    let guard = registry.lock().ok()?;
    guard
        .get(&key)
        .map(|entry| format!("http://127.0.0.1:{}/mcp", entry.handle.port()))
}

/// Return the active non-empty bootstrap bearer token for the MCP gateway owning
/// `workspace_root`, checking the in-process registry first and falling back to an
/// existing `.agents/mcp_config.json` token bound to the live gateway port.
pub(crate) fn active_gateway_bootstrap_token(workspace_root: &Path) -> Option<String> {
    let key = canonical_workspace_key(workspace_root);
    if let Some(registry) = WORKSPACE_MCP_GATEWAYS.get() {
        if let Ok(guard) = registry.lock() {
            if let Some(existing) = guard.get(&key) {
                let tok = existing.bootstrap_token.trim();
                if !tok.is_empty() {
                    return Some(tok.to_owned());
                }
            }
        }
    }
    if let Some(port) = read_gateway_meta_port(&key).or_else(|| read_mcp_config_port(&key)) {
        if let Some(tok) = read_existing_mcp_config_token(&key, port) {
            return Some(tok);
        }
    }
    None
}

/// Shuts down and unregisters the in-process embedded MCP gateway for `workspace_root`,
/// releasing its listening port and cleaning up `.agents/mcp_gateway.json` if owned by this process.
pub fn shutdown_workspace_mcp_gateway(workspace_root: &Path) {
    let key = canonical_workspace_key(workspace_root);
    let removed = {
        let Some(registry) = WORKSPACE_MCP_GATEWAYS.get() else {
            return;
        };
        let Ok(mut guard) = registry.lock() else {
            return;
        };
        if let Some(entry) = guard.get(&key) {
            entry.handle.cleanup_listener_and_meta_once();
        }
        guard.remove(&key)
    };
    drop(removed);
}

pub fn notify_workspace_consultation(workspace_root: &Path) {
    let Some(registry) = WORKSPACE_MCP_GATEWAYS.get() else {
        return;
    };
    let key = canonical_workspace_key(workspace_root);
    if let Ok(guard) = registry.lock() {
        if let Some(entry) = guard.get(&key) {
            entry.handle.notify_consultation_updated();
        }
    }
    if let Some(rt) = WORKSPACE_MCP_RUNTIME.get() {
        let key_clone = key;
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Some(reg) = WORKSPACE_MCP_GATEWAYS.get() {
                if let Ok(guard) = reg.lock() {
                    if let Some(entry) = guard.get(&key_clone) {
                        entry.handle.notify_consultation_updated();
                    }
                }
            }
        });
    }
}

#[derive(Clone, Debug)]
pub struct McpGatewayConfig {
    pub workspace_root: PathBuf,
    pub public_base_url: Option<String>,
    pub allowed_public_hosts: Vec<String>,
    pub bootstrap_bearer_token: Option<String>,
}

pub struct McpGatewayHandle {
    pub local_addr: SocketAddr,
    workspace_root: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    pub consultation_notify: watch::Sender<u64>,
    #[allow(dead_code)]
    oauth_state: Arc<Mutex<OAuthState>>,
    cleaned_up: AtomicBool,
}

fn cleanup_gateway_meta_if_owned(workspace_root: &Path, port: u16) {
    let meta_path = workspace_root.join(".agents").join("mcp_gateway.json");
    let Ok(raw) = std::fs::read(&meta_path) else {
        return;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
        return;
    };
    let recorded_pid = val.get("pid").and_then(Value::as_u64);
    let recorded_port = val.get("port").and_then(Value::as_u64);
    if recorded_pid == Some(u64::from(std::process::id()))
        && recorded_port == Some(u64::from(port))
    {
        let _ = std::fs::remove_file(&meta_path);
    }
}

fn remove_registered_gateway_if_matching(workspace_root: &Path, port: u16) {
    let Some(registry) = WORKSPACE_MCP_GATEWAYS.get() else {
        return;
    };
    let removed = {
        let Ok(mut guard) = registry.lock() else {
            return;
        };
        if guard
            .get(workspace_root)
            .is_some_and(|entry| entry.handle.port() == port)
        {
            guard.remove(workspace_root)
        } else {
            None
        }
    };
    drop(removed);
}

impl McpGatewayHandle {
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    pub fn notify_consultation_updated(&self) {
        let next = self.consultation_notify.borrow().wrapping_add(1);
        let _ = self.consultation_notify.send(next);
    }

    fn cleanup_listener_and_meta_once(&self) -> bool {
        if self.cleaned_up.swap(true, Ordering::AcqRel) {
            return false;
        }
        let _ = self.shutdown_tx.send(true);
        cleanup_gateway_meta_if_owned(&self.workspace_root, self.port());
        true
    }

    fn cleanup_runtime_registration(&self) {
        if !self.cleanup_listener_and_meta_once() {
            return;
        }
        remove_registered_gateway_if_matching(&self.workspace_root, self.port());
    }

    pub fn shutdown(&self) {
        self.cleanup_runtime_registration();
    }
}

impl Drop for McpGatewayHandle {
    fn drop(&mut self) {
        self.cleanup_runtime_registration();
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn hash_oauth_secret(raw: &str) -> [u8; 32] {
    Sha256::digest(raw.as_bytes()).into()
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Clone, Debug)]
struct RegisteredOAuthClient {
    redirect_uris: Vec<String>,
    client_secret_hash: Option<[u8; 32]>,
}

#[derive(Clone, Debug)]
struct PendingAuthCode {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scope: String,
    expires_at_ms: i64,
}

#[derive(Clone, Debug)]
struct IssuedOAuthToken {
    client_id: String,
    scope: String,
    expires_at_ms: i64,
}

#[derive(Default)]
struct OAuthState {
    clients: BTreeMap<String, RegisteredOAuthClient>,
    client_order: VecDeque<String>,
    auth_codes: BTreeMap<[u8; 32], PendingAuthCode>,
    auth_code_order: VecDeque<[u8; 32]>,
    access_tokens: BTreeMap<[u8; 32], IssuedOAuthToken>,
    access_token_order: VecDeque<[u8; 32]>,
    refresh_tokens: BTreeMap<[u8; 32], IssuedOAuthToken>,
    refresh_token_order: VecDeque<[u8; 32]>,
}

impl OAuthState {
    fn prune_expired(&mut self, now_ms: i64) {
        self.auth_codes.retain(|_, v| v.expires_at_ms > now_ms);
        self.auth_code_order
            .retain(|k| self.auth_codes.contains_key(k));
        self.access_tokens.retain(|_, v| v.expires_at_ms > now_ms);
        self.access_token_order
            .retain(|k| self.access_tokens.contains_key(k));
        self.refresh_tokens.retain(|_, v| v.expires_at_ms > now_ms);
        self.refresh_token_order
            .retain(|k| self.refresh_tokens.contains_key(k));
    }

    fn insert_client(&mut self, client_id: String, client: RegisteredOAuthClient) {
        if !self.clients.contains_key(&client_id) {
            while self.clients.len() >= MAX_OAUTH_CLIENTS {
                if let Some(oldest) = self.client_order.pop_front() {
                    self.clients.remove(&oldest);
                } else if let Some(first_key) = self.clients.keys().next().cloned() {
                    self.clients.remove(&first_key);
                } else {
                    break;
                }
            }
            self.client_order.push_back(client_id.clone());
        }
        self.clients.insert(client_id, client);
    }

    fn insert_auth_code(&mut self, code: &str, pending: PendingAuthCode, now_ms: i64) {
        self.prune_expired(now_ms);
        let digest = hash_oauth_secret(code);
        while self.auth_codes.len() >= MAX_OAUTH_AUTH_CODES {
            if let Some(oldest) = self.auth_code_order.pop_front() {
                self.auth_codes.remove(&oldest);
            } else if let Some(first_key) = self.auth_codes.keys().next().copied() {
                self.auth_codes.remove(&first_key);
            } else {
                break;
            }
        }
        self.auth_codes.insert(digest, pending);
        self.auth_code_order.push_back(digest);
    }

    fn take_auth_code(&mut self, code: &str, now_ms: i64) -> Option<PendingAuthCode> {
        self.prune_expired(now_ms);
        let digest = hash_oauth_secret(code);
        let removed = self.auth_codes.remove(&digest)?;
        self.auth_code_order.retain(|k| !ct_eq_bytes(k, &digest));
        Some(removed)
    }

    fn insert_access_token(&mut self, token: &str, meta: IssuedOAuthToken, now_ms: i64) {
        self.prune_expired(now_ms);
        let digest = hash_oauth_secret(token);
        while self.access_tokens.len() >= MAX_OAUTH_ACCESS_TOKENS {
            if let Some(oldest) = self.access_token_order.pop_front() {
                self.access_tokens.remove(&oldest);
            } else if let Some(first_key) = self.access_tokens.keys().next().copied() {
                self.access_tokens.remove(&first_key);
            } else {
                break;
            }
        }
        self.access_tokens.insert(digest, meta);
        self.access_token_order.push_back(digest);
    }

    fn validate_access_token(&mut self, presented: &str, now_ms: i64) -> Option<IssuedOAuthToken> {
        self.prune_expired(now_ms);
        let digest = hash_oauth_secret(presented);
        let (stored_key, meta) = self.access_tokens.get_key_value(&digest)?;
        if ct_eq_bytes(stored_key, &digest) && meta.expires_at_ms > now_ms {
            Some(meta.clone())
        } else {
            None
        }
    }

    fn insert_refresh_token(&mut self, token: &str, meta: IssuedOAuthToken, now_ms: i64) {
        self.prune_expired(now_ms);
        let digest = hash_oauth_secret(token);
        while self.refresh_tokens.len() >= MAX_OAUTH_REFRESH_TOKENS {
            if let Some(oldest) = self.refresh_token_order.pop_front() {
                self.refresh_tokens.remove(&oldest);
            } else if let Some(first_key) = self.refresh_tokens.keys().next().copied() {
                self.refresh_tokens.remove(&first_key);
            } else {
                break;
            }
        }
        self.refresh_tokens.insert(digest, meta);
        self.refresh_token_order.push_back(digest);
    }

    fn take_refresh_token(&mut self, token: &str, now_ms: i64) -> Option<IssuedOAuthToken> {
        self.prune_expired(now_ms);
        let digest = hash_oauth_secret(token);
        let removed = self.refresh_tokens.remove(&digest)?;
        self.refresh_token_order.retain(|k| !ct_eq_bytes(k, &digest));
        Some(removed)
    }
}

pub async fn spawn_mcp_gateway(
    port: u16,
    config: McpGatewayConfig,
) -> Result<McpGatewayHandle, String> {
    let listener = match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(ipv4_err) if ipv4_err.kind() != std::io::ErrorKind::AddrInUse => {
            TcpListener::bind(("::1", port)).await.map_err(|ipv6_err| {
                format!(
                    "failed to bind MCP gateway on 127.0.0.1:{port} ({ipv4_err}) or [::1]:{port} ({ipv6_err})"
                )
            })?
        }
        Err(e) => return Err(format!("failed to bind MCP gateway on 127.0.0.1:{port}: {e}")),
    };
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to read MCP gateway local_addr: {e}"))?;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (consultation_notify, consultation_rx) = watch::channel(0u64);
    let workspace_root = canonical_workspace_key(&config.workspace_root);
    let cfg = Arc::new(config);
    let oauth_state = Arc::new(Mutex::new(OAuthState::default()));
    let oauth_handle = Arc::clone(&oauth_state);
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS));

    if local_addr.is_ipv4() {
        if let Ok(v6_listener) = TcpListener::bind(("::1", local_addr.port())).await {
            if let Ok(v6_addr) = v6_listener.local_addr() {
                let mut v6_shutdown = shutdown_rx.clone();
                let v6_cfg = Arc::clone(&cfg);
                let v6_oauth = Arc::clone(&oauth_state);
                let v6_rx = consultation_rx.clone();
                let v6_sem = Arc::clone(&conn_sem);
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = v6_shutdown.changed() => {
                                if *v6_shutdown.borrow() {
                                    break;
                                }
                            }
                            accept_res = v6_listener.accept() => {
                                let Ok((stream, _peer)) = accept_res else {
                                    continue;
                                };
                                let Ok(permit) = Arc::clone(&v6_sem).try_acquire_owned() else {
                                    drop(stream);
                                    continue;
                                };
                                let cfg_c = Arc::clone(&v6_cfg);
                                let oauth_c = Arc::clone(&v6_oauth);
                                let rx_c = v6_rx.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    let _ = handle_connection(stream, v6_addr, cfg_c, oauth_c, rx_c).await;
                                });
                            }
                        }
                    }
                });
            }
        }
    }

    let v4_sem = Arc::clone(&conn_sem);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let Ok((stream, _peer)) = accept_res else {
                        continue;
                    };
                    let Ok(permit) = Arc::clone(&v4_sem).try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let cfg_c = Arc::clone(&cfg);
                    let oauth_c = Arc::clone(&oauth_state);
                    let rx_c = consultation_rx.clone();
                    let bound_addr = local_addr;
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = handle_connection(stream, bound_addr, cfg_c, oauth_c, rx_c).await;
                    });
                }
            }
        }
    });

    Ok(McpGatewayHandle {
        local_addr,
        workspace_root,
        shutdown_tx,
        consultation_notify,
        oauth_state: oauth_handle,
        cleaned_up: AtomicBool::new(false),
    })
}

fn is_http_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn contains_http_control_char(s: &str, allow_tab: bool) -> bool {
    s.bytes()
        .any(|b| (b < 0x20 && !(allow_tab && b == b'\t')) || b == 0x7f)
}

fn parse_strict_content_length(raw: &str) -> Result<usize, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid Content-Length header");
    }
    trimmed
        .parse::<usize>()
        .map_err(|_| "invalid Content-Length header")
}

fn sanitize_mcp_protocol_version(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        Some(trimmed)
    } else {
        None
    }
}

fn sanitize_validated_origin(raw: Option<&str>) -> Result<Option<String>, &'static str> {
    let Some(orig_raw) = raw else {
        return Ok(None);
    };
    if contains_http_control_char(orig_raw, false) {
        return Err("invalid Origin header");
    }
    let orig = orig_raw.trim();
    if orig.is_empty() {
        return Ok(None);
    }
    if orig.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err("invalid Origin header");
    }
    if is_valid_chrome_extension_origin(orig) {
        return Ok(Some(orig.to_owned()));
    }
    let parsed = Url::parse(orig).map_err(|_| "invalid Origin header")?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("invalid Origin header");
    }
    if parsed.path() != "/" || orig.ends_with('/') {
        return Err("invalid Origin header");
    }
    let serialized = parsed.origin().ascii_serialization();
    if serialized.is_empty()
        || serialized == "null"
        || contains_http_control_char(&serialized, false)
    {
        return Err("invalid Origin header");
    }
    Ok(Some(serialized))
}

async fn handle_connection(
    mut stream: TcpStream,
    local_addr: SocketAddr,
    cfg: Arc<McpGatewayConfig>,
    oauth_state: Arc<Mutex<OAuthState>>,
    mut consult_rx: watch::Receiver<u64>,
) -> Result<(), String> {
    let mut raw = Vec::with_capacity(4096);
    let mut buf = [0u8; 4096];
    let header_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let header_end = loop {
        let remaining = header_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            write_http(
                &mut stream,
                408,
                "application/json",
                r#"{"error":"header read timeout"}"#,
                "",
            )
            .await;
            return Ok(());
        }
        let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(format!("read error: {e}")),
            Err(_) => {
                write_http(
                    &mut stream,
                    408,
                    "application/json",
                    r#"{"error":"header read timeout"}"#,
                    "",
                )
                .await;
                return Ok(());
            }
        };
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() > 65536 {
            write_http(
                &mut stream,
                431,
                "application/json",
                r#"{"error":"headers too large"}"#,
                "",
            )
            .await;
            return Ok(());
        }
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    if req_line.is_empty() || contains_http_control_char(req_line, false) {
        write_http(
            &mut stream,
            400,
            "application/json",
            r#"{"error":"malformed HTTP request line"}"#,
            "",
        )
        .await;
        return Ok(());
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_path, ""),
    };

    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if line.contains('\r') || line.contains('\n') || line.contains('\0') {
            write_http(
                &mut stream,
                400,
                "application/json",
                r#"{"error":"malformed HTTP header (control characters rejected)"}"#,
                "",
            )
            .await;
            return Ok(());
        }
        let Some((k, v)) = line.split_once(':') else {
            write_http(
                &mut stream,
                400,
                "application/json",
                r#"{"error":"malformed HTTP header"}"#,
                "",
            )
            .await;
            return Ok(());
        };
        if k.is_empty() || !k.bytes().all(is_http_tchar) {
            write_http(
                &mut stream,
                400,
                "application/json",
                r#"{"error":"invalid HTTP header name"}"#,
                "",
            )
            .await;
            return Ok(());
        }
        if contains_http_control_char(v, true) {
            write_http(
                &mut stream,
                400,
                "application/json",
                r#"{"error":"invalid HTTP header value"}"#,
                "",
            )
            .await;
            return Ok(());
        }
        let key = k.to_ascii_lowercase();
        let val = v.trim().to_owned();
        if matches!(
            key.as_str(),
            "host"
                | "origin"
                | "content-length"
                | "authorization"
                | "transfer-encoding"
                | "mcp-protocol-version"
        ) && headers.contains_key(&key)
        {
            write_http(
                &mut stream,
                400,
                "application/json",
                r#"{"error":"duplicate security-sensitive header"}"#,
                "",
            )
            .await;
            return Ok(());
        }
        headers.insert(key, val);
    }

    if headers.contains_key("transfer-encoding") && headers.contains_key("content-length") {
        write_http(
            &mut stream,
            400,
            "application/json",
            r#"{"error":"conflicting Transfer-Encoding and Content-Length headers"}"#,
            "",
        )
        .await;
        return Ok(());
    }

    let is_chunked = if let Some(te) = headers.get("transfer-encoding") {
        if te.trim().eq_ignore_ascii_case("chunked") {
            true
        } else {
            write_http(
                &mut stream,
                400,
                "application/json",
                r#"{"error":"unsupported Transfer-Encoding header"}"#,
                "",
            )
            .await;
            return Ok(());
        }
    } else {
        false
    };

    let parsed_content_len: usize = if let Some(cl_raw) = headers.get("content-length") {
        match parse_strict_content_length(cl_raw) {
            Ok(len) => len,
            Err(msg) => {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": msg}).to_string(),
                    "",
                )
                .await;
                return Ok(());
            }
        }
    } else {
        0
    };

    let validated_mcp_proto = match headers.get("mcp-protocol-version") {
        Some(raw_proto) => match sanitize_mcp_protocol_version(raw_proto) {
            Some(clean) => Some(clean.to_owned()),
            None => {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    r#"{"error":"invalid MCP-Protocol-Version header"}"#,
                    "",
                )
                .await;
                return Ok(());
            }
        },
        None => None,
    };

    let sanitized_origin = match sanitize_validated_origin(headers.get("origin").map(String::as_str)) {
        Ok(opt) => opt,
        Err(msg) => {
            write_http(
                &mut stream,
                400,
                "application/json",
                &json!({"error": msg}).to_string(),
                "",
            )
            .await;
            return Ok(());
        }
    };

    let mut allowed_hosts = cfg.allowed_public_hosts.clone();
    if let Some(pub_url) = cfg.public_base_url.as_deref() {
        if let Some(h) = tunnel_manager::extract_host(pub_url) {
            if !allowed_hosts.iter().any(|x| x.eq_ignore_ascii_case(&h)) {
                allowed_hosts.push(h);
            }
        }
    }
    if let Err(msg) = validate_host_and_origin(
        headers.get("host").map(String::as_str),
        sanitized_origin.as_deref(),
        &allowed_hosts,
    ) {
        write_http(
            &mut stream,
            403,
            "application/json",
            &json!({"error": msg}).to_string(),
            "",
        )
        .await;
        return Ok(());
    }

    let validated_origin = sanitized_origin.as_deref();
    let wants_pna = headers
        .get("access-control-request-private-network")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        || headers
            .get("access-control-request-local-network")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let is_loopback_host = is_loopback_host_header(headers.get("host").map(String::as_str));
    let cors_headers = format_cors_headers(validated_origin, wants_pna, false);
    let preflight_headers = format_cors_headers(validated_origin, wants_pna, true);
    let is_workcell_path = path == "/workcell" || path.starts_with("/workcell/");

    if is_workcell_path
        && (!is_loopback_host
            || !workcell_origin_allowed(
                validated_origin,
                local_addr.port(),
                &headers,
                method == "OPTIONS",
            ))
    {
        write_http(
            &mut stream,
            403,
            "application/json",
            r#"{"error":"workcell bridge is restricted to same-origin loopback or verified Chrome ACP bridge extension requests"}"#,
            "",
        )
        .await;
        return Ok(());
    }

    if method == "OPTIONS" {
        let is_known_cors_path = matches!(
            path,
            "/mcp"
                | "/mcp/"
                | "/"
                | "/healthz"
                | "/.well-known/oauth-protected-resource"
                | "/.well-known/oauth-protected-resource/mcp"
                | "/.well-known/oauth-authorization-server"
                | "/.well-known/openid-configuration"
                | "/oauth/register"
                | "/oauth/authorize"
                | "/oauth/token"
        ) || (is_loopback_host && is_workcell_path);
        if is_known_cors_path {
            write_http_empty(&mut stream, 204, &preflight_headers).await;
            return Ok(());
        }
        write_http(
            &mut stream,
            404,
            "application/json",
            r#"{"error":"not found"}"#,
            &cors_headers,
        )
        .await;
        return Ok(());
    }

    if headers
        .get("expect")
        .is_some_and(|v| v.to_ascii_lowercase().contains("100-continue"))
    {
        if parsed_content_len > MAX_HTTP_BODY_BYTES {
            write_http(
                &mut stream,
                413,
                "application/json",
                r#"{"error":"payload too large"}"#,
                &cors_headers,
            )
            .await;
            return Ok(());
        }
        write_all_with_timeout(&mut stream, b"HTTP/1.1 100 Continue\r\n\r\n").await;
    }

    let body_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let body = if is_chunked {
        let mut wire = raw[(header_end + 4)..].to_vec();
        let mut decoded = Vec::new();
        loop {
            while !wire.windows(2).any(|w| w == b"\r\n") {
                let remaining = body_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                    return Ok(());
                }
                let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => return Err(format!("chunked body read error: {e}")),
                    Err(_) => {
                        write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                        return Ok(());
                    }
                };
                if n == 0 {
                    write_http(&mut stream, 400, "application/json", r#"{"error":"truncated chunked request body"}"#, &cors_headers).await;
                    return Ok(());
                }
                wire.extend_from_slice(&buf[..n]);
                if wire.len() > MAX_HTTP_BODY_BYTES + 65536 {
                    write_http(&mut stream, 413, "application/json", r#"{"error":"payload too large"}"#, &cors_headers).await;
                    return Ok(());
                }
            }
            let Some(line_rel) = wire.windows(2).position(|w| w == b"\r\n") else {
                write_http(&mut stream, 400, "application/json", r#"{"error":"truncated chunked request body"}"#, &cors_headers).await;
                return Ok(());
            };
            let size_line = String::from_utf8_lossy(&wire[..line_rel]);
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                write_http(&mut stream, 400, "application/json", r#"{"error":"invalid chunk size"}"#, &cors_headers).await;
                return Ok(());
            }
            let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
                write_http(&mut stream, 400, "application/json", r#"{"error":"invalid chunk size"}"#, &cors_headers).await;
                return Ok(());
            };
            wire.drain(..line_rel + 2);
            if chunk_len == 0 {
                // Verify final CRLF / trailer block terminator.
                while !wire.starts_with(b"\r\n") && !wire.windows(4).any(|w| w == b"\r\n\r\n") {
                    let remaining =
                        body_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                        return Ok(());
                    }
                    let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
                        Ok(Ok(n)) => n,
                        Ok(Err(e)) => return Err(format!("chunked trailer read error: {e}")),
                        Err(_) => {
                            write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                            return Ok(());
                        }
                    };
                    if n == 0 {
                        write_http(&mut stream, 400, "application/json", r#"{"error":"truncated chunked trailer"}"#, &cors_headers).await;
                        return Ok(());
                    }
                    wire.extend_from_slice(&buf[..n]);
                    if wire.len() > 16384 {
                        write_http(&mut stream, 431, "application/json", r#"{"error":"chunked trailers too large"}"#, &cors_headers).await;
                        return Ok(());
                    }
                }
                break;
            }
            if decoded.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
                write_http(&mut stream, 413, "application/json", r#"{"error":"payload too large"}"#, &cors_headers).await;
                return Ok(());
            }
            let needed = chunk_len.saturating_add(2);
            while wire.len() < needed {
                let remaining = body_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                    return Ok(());
                }
                let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => return Err(format!("chunked body read error: {e}")),
                    Err(_) => {
                        write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                        return Ok(());
                    }
                };
                if n == 0 {
                    write_http(&mut stream, 400, "application/json", r#"{"error":"truncated chunked request body"}"#, &cors_headers).await;
                    return Ok(());
                }
                wire.extend_from_slice(&buf[..n]);
                if wire.len() > MAX_HTTP_BODY_BYTES + 65536 {
                    write_http(&mut stream, 413, "application/json", r#"{"error":"payload too large"}"#, &cors_headers).await;
                    return Ok(());
                }
            }
            if &wire[chunk_len..needed] != b"\r\n" {
                write_http(&mut stream, 400, "application/json", r#"{"error":"malformed chunk terminator"}"#, &cors_headers).await;
                return Ok(());
            }
            decoded.extend_from_slice(&wire[..chunk_len]);
            wire.drain(..needed);
        }
        decoded
    } else {
        let content_len = parsed_content_len;
        if content_len > MAX_HTTP_BODY_BYTES {
            write_http(
                &mut stream,
                413,
                "application/json",
                r#"{"error":"payload too large"}"#,
                &cors_headers,
            )
            .await;
            return Ok(());
        }
        let mut body = raw[(header_end + 4)..].to_vec();
        while body.len() < content_len {
            let remaining = body_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                return Ok(());
            }
            let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(format!("body read error: {e}")),
                Err(_) => {
                    write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                    return Ok(());
                }
            };
            if n == 0 {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    r#"{"error":"truncated request body"}"#,
                    &cors_headers,
                )
                .await;
                return Ok(());
            }
            body.extend_from_slice(&buf[..n]);
            if body.len() > content_len + 65536 {
                break;
            }
        }
        body.truncate(content_len);
        body
    };

    let default_base = match local_addr {
        SocketAddr::V4(a) => format!("http://{a}"),
        SocketAddr::V6(a) => format!("http://[{}]:{}", a.ip(), a.port()),
    };

    if method == "GET"
        && matches!(
            path,
            "/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp"
        )
    {
        let base = cfg.public_base_url.as_deref().unwrap_or(&default_base);
        let resp = oauth_protected_resource_metadata(base).to_string();
        write_http(&mut stream, 200, "application/json", &resp, &cors_headers).await;
        return Ok(());
    }
    if method == "GET"
        && matches!(
            path,
            "/.well-known/oauth-authorization-server" | "/.well-known/openid-configuration"
        )
    {
        let base = cfg.public_base_url.as_deref().unwrap_or(&default_base);
        let resp = oauth_authorization_server_metadata(base).to_string();
        write_http(&mut stream, 200, "application/json", &resp, &cors_headers).await;
        return Ok(());
    }
    if matches!(method, "GET" | "HEAD") && path == "/healthz" {
        let port = local_addr.port();
        let body_str = if is_loopback_host {
            let canon_root = canonical_workspace_key(&cfg.workspace_root);
            json!({
                "ok": true,
                "port": port,
                "pid": std::process::id(),
                "workspace_root": canon_root.to_string_lossy(),
                "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
            })
            .to_string()
        } else {
            r#"{"ok":true}"#.to_owned()
        };
        if method == "HEAD" {
            write_http_head(
                &mut stream,
                200,
                "application/json",
                body_str.len(),
                &cors_headers,
            )
            .await;
        } else {
            write_http(&mut stream, 200, "application/json", &body_str, &cors_headers).await;
        }
        return Ok(());
    }

    if is_workcell_path {
        let port = local_addr.port();
        let is_json_ct = headers.get("content-type").is_some_and(|ct| {
            let media_type = ct.split(';').next().unwrap_or("").trim();
            media_type.eq_ignore_ascii_case("application/json")
        });
        let bad_post_ct = method == "POST" && !is_json_ct;
        if bad_post_ct {
            write_http(
                &mut stream,
                403,
                "application/json",
                r#"{"error":"workcell bridge POST requests require application/json Content-Type"}"#,
                "",
            )
            .await;
            return Ok(());
        }
        if method == "GET" && path == "/workcell/api/bridge/status" {
            let status = browser_bridge_status(&cfg.workspace_root);
            let (queued_count, running_count) = count_active_browser_tasks(&cfg.workspace_root);
            let canon_root = canonical_workspace_key(&cfg.workspace_root);
            let (cb_until, cb_reason) = if status.circuit_breaker_until_unix > 0 {
                let reason = status
                    .circuit_breaker_reason
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_BROWSER_CIRCUIT_BREAKER_REASON.to_owned());
                (status.circuit_breaker_until_unix, Some(reason))
            } else {
                (0, None)
            };
            let browser_budget = browser_budget_status_json(Some(&status));
            let (routing_strategy, budget_preset) = fabric_routing_and_budget_policy();
            let browser_budget_preset = budget_preset.or_else(|| {
                browser_budget
                    .get("preset")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            });
            let resp = json!({
                "ok": true,
                "port": port,
                "pid": std::process::id(),
                "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
                "workspace_root": canon_root.to_string_lossy(),
                "bridge": &status,
                "expected_extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
                "extension_outdated": status.is_extension_outdated(),
                "detected_plan": &status.detected_plan,
                "routing_strategy": routing_strategy,
                "browser_budget_preset": browser_budget_preset,
                "active_browser_tasks": running_count + queued_count,
                "running_browser_tasks": running_count,
                "queued_browser_tasks": queued_count,
                "circuit_breaker_until_unix": cb_until,
                "circuit_breaker_reason": cb_reason,
                "circuit_breaker_cleared_at_unix": status.circuit_breaker_cleared_at_unix,
                "browser_budget": browser_budget,
                "max_browser_concurrency": browser_max_concurrency(),
            });
            write_http_no_store(
                &mut stream,
                200,
                "application/json",
                &resp.to_string(),
                &cors_headers,
            )
            .await;
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/bridge/heartbeat" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            let incoming_sessions =
                parse_incoming_active_sessions(&parsed).unwrap_or_default();
            let cancelled_tasks =
                collect_terminal_session_tasks(&cfg.workspace_root, &incoming_sessions);
            let _ = update_browser_bridge_heartbeat(&cfg.workspace_root, &parsed);
            let status = browser_bridge_status(&cfg.workspace_root);
            let pending = collect_pending_browser_tasks(&cfg.workspace_root).unwrap_or_default();
            let canon_root = canonical_workspace_key(&cfg.workspace_root);
            let (cb_until, cb_reason) = if status.circuit_breaker_until_unix > 0 {
                let reason = status
                    .circuit_breaker_reason
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_BROWSER_CIRCUIT_BREAKER_REASON.to_owned());
                (status.circuit_breaker_until_unix, Some(reason))
            } else {
                (0, None)
            };
            let browser_budget = browser_budget_status_json(Some(&status));
            let (routing_strategy, budget_preset) = fabric_routing_and_budget_policy();
            let browser_budget_preset = budget_preset.or_else(|| {
                browser_budget
                    .get("preset")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            });
            let resp = json!({
                "ok": true,
                "port": port,
                "pid": std::process::id(),
                "workspace_root": canon_root.to_string_lossy(),
                "server_time_unix": crate::neural::now(),
                "bridge": &status,
                "expected_extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
                "extension_outdated": status.is_extension_outdated(),
                "detected_plan": &status.detected_plan,
                "routing_strategy": routing_strategy,
                "browser_budget_preset": browser_budget_preset,
                "circuit_breaker_until_unix": cb_until,
                "circuit_breaker_reason": cb_reason,
                "circuit_breaker_cleared_at_unix": status.circuit_breaker_cleared_at_unix,
                "browser_budget": browser_budget,
                "max_browser_concurrency": browser_max_concurrency(),
                "pending_tasks": pending,
                "cancelled_tasks": cancelled_tasks,
            });
            write_http_no_store(
                &mut stream,
                200,
                "application/json",
                &resp.to_string(),
                &cors_headers,
            )
            .await;
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/bridge/cooldown" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            let clear = parsed
                .get("clear")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let resp = if clear {
                clear_browser_circuit_breaker(&cfg.workspace_root);
                let status = browser_bridge_status(&cfg.workspace_root);
                let browser_budget = browser_budget_status_json(Some(&status));
                json!({
                    "ok": true,
                    "circuit_breaker_until_unix": status.circuit_breaker_until_unix,
                    "circuit_breaker_reason": status.circuit_breaker_reason,
                    "circuit_breaker_cleared_at_unix": status.circuit_breaker_cleared_at_unix,
                    "browser_budget": browser_budget,
                    "max_browser_concurrency": browser_max_concurrency(),
                })
            } else {
                let reason = parsed
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_BROWSER_CIRCUIT_BREAKER_REASON)
                    .to_owned();
                let default_secs =
                    if is_severe_browser_safety_error(&reason)
                        && !is_routine_signin_breaker_reason(&reason)
                    {
                        SEVERE_BROWSER_CIRCUIT_BREAKER_SECS
                    } else {
                        default_browser_circuit_breaker_secs()
                    };
                let min_secs = browser_circuit_breaker_min_secs(&reason);
                let cooldown_secs = parsed
                    .get("cooldown_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(default_secs)
                    .clamp(min_secs, SEVERE_BROWSER_CIRCUIT_BREAKER_SECS);
                let task_id = parsed
                    .get("task_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let until = trigger_browser_circuit_breaker(
                    &cfg.workspace_root,
                    cooldown_secs,
                    &reason,
                );
                record_browser_acp_event(
                    &cfg.workspace_root,
                    task_id,
                    "circuit_breaker_triggered",
                    Some(reason.clone()),
                    None,
                    None,
                    None,
                    Some("cooldown".to_owned()),
                    Some(json!({
                        "circuit_breaker_until_unix": until,
                        "cooldown_secs": cooldown_secs,
                        "reason": reason,
                    })),
                );
                let status = browser_bridge_status(&cfg.workspace_root);
                let effective_until = status.circuit_breaker_until_unix.max(until);
                let effective_reason = status
                    .circuit_breaker_reason
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| reason.clone());
                let browser_budget = browser_budget_status_json(Some(&status));
                json!({
                    "ok": true,
                    "circuit_breaker_until_unix": effective_until,
                    "circuit_breaker_reason": effective_reason,
                    "circuit_breaker_cleared_at_unix": status.circuit_breaker_cleared_at_unix,
                    "reason": reason,
                    "browser_budget": browser_budget,
                    "max_browser_concurrency": browser_max_concurrency(),
                })
            };
            write_http_no_store(
                &mut stream,
                200,
                "application/json",
                &resp.to_string(),
                &cors_headers,
            )
            .await;
            return Ok(());
        }
        if method == "GET" && path == "/workcell/api/bridge/poll" {
            match collect_pending_browser_tasks(&cfg.workspace_root) {
                Ok(tasks) => {
                    let resp = json!({
                        "ok": true,
                        "port": port,
                        "server_time_unix": crate::neural::now(),
                        "tasks": tasks,
                    });
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &resp.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        500,
                        "application/json",
                        &json!({"ok": false, "error": err}).to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "GET" && path == "/workcell/api/bridge/events" {
            let qmap = parse_oauth_params(query);
            let tid = qmap.get("task_id").map(String::as_str).filter(|s| !s.is_empty());
            let after_seq = qmap
                .get("after_seq")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let events = list_browser_acp_events(&cfg.workspace_root, tid, after_seq);
            let next_seq = events.last().map(|e| e.seq).unwrap_or(after_seq);
            let resp = json!({
                "ok": true,
                "after_seq": after_seq,
                "next_seq": next_seq,
                "events": events,
            });
            write_http_no_store(
                &mut stream,
                200,
                "application/json",
                &resp.to_string(),
                &cors_headers,
            )
            .await;
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/claim" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            match handle_browser_claim(&cfg.workspace_root, port, &parsed) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        err.status,
                        "application/json",
                        &err.body.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/stream" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            match handle_browser_stream(&cfg.workspace_root, &parsed) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        400,
                        "application/json",
                        &json!({"ok": false, "error": err}).to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/acp-tool" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            match handle_browser_acp_tool(&cfg.workspace_root, &parsed, &mut consult_rx).await {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        400,
                        "application/json",
                        &json!({"ok": false, "error": err}).to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "GET" && path == "/workcell/api/poll" {
            let qmap = parse_oauth_params(query);
            let task_id = qmap.get("task_id").map(String::as_str).unwrap_or("");
            let consultation_id = qmap.get("consultation_id").map(String::as_str).unwrap_or("");
            let args = json!({ "task_id": task_id, "consultation_id": consultation_id });
            let lease = resolve_companion_lease_token(&cfg.workspace_root, task_id, &args);
            match lease.and_then(|tok| handle_poll_tool(&cfg.workspace_root, &tok, false, &args)) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        400,
                        "application/json",
                        &json!({"ok": false, "error": err}).to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "GET" && path == "/workcell/api/state" {
            match handle_workcell_state(&cfg.workspace_root) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        500,
                        "application/json",
                        &json!({"error": err}).to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/consult" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            let task_id = parsed.get("task_id").and_then(Value::as_str).unwrap_or("");
            let lease = resolve_companion_lease_token(&cfg.workspace_root, task_id, &parsed);
            match lease {
                Ok(tok) => match handle_consult_tool(&cfg.workspace_root, &tok, false, &parsed, &mut consult_rx).await {
                    Ok(val) => write_http_no_store(&mut stream, 200, "application/json", &val.to_string(), &cors_headers).await,
                    Err(err) => write_http_no_store(&mut stream, 400, "application/json", &json!({"error": err}).to_string(), &cors_headers).await,
                },
                Err(err) => write_http_no_store(&mut stream, 400, "application/json", &json!({"error": err}).to_string(), &cors_headers).await,
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/progress" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            let task_id = parsed.get("task_id").and_then(Value::as_str).unwrap_or("");
            let lease = resolve_companion_lease_token(&cfg.workspace_root, task_id, &parsed);
            match lease.and_then(|tok| handle_report_progress_tool(&cfg.workspace_root, &tok, false, &parsed)) {
                Ok(val) => write_http_no_store(&mut stream, 200, "application/json", &val.to_string(), &cors_headers).await,
                Err(err) => write_http_no_store(&mut stream, 400, "application/json", &json!({"error": err}).to_string(), &cors_headers).await,
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/complete" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            match handle_browser_complete(&cfg.workspace_root, &parsed) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        err.status,
                        "application/json",
                        &err.body.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/fail" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            match handle_browser_fail(&cfg.workspace_root, Some(port), &parsed) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        err.status,
                        "application/json",
                        &err.body.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/envelope" {
            match handle_workcell_envelope_submit(&cfg.workspace_root, &body) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        400,
                        "application/json",
                        &json!({"error": err}).to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if path == "/workcell/api" || path.starts_with("/workcell/api/") {
            let is_known_api = matches!(
                path,
                "/workcell/api/bridge/status"
                    | "/workcell/api/bridge/heartbeat"
                    | "/workcell/api/bridge/cooldown"
                    | "/workcell/api/bridge/poll"
                    | "/workcell/api/bridge/events"
                    | "/workcell/api/claim"
                    | "/workcell/api/stream"
                    | "/workcell/api/acp-tool"
                    | "/workcell/api/fail"
                    | "/workcell/api/poll"
                    | "/workcell/api/state"
                    | "/workcell/api/consult"
                    | "/workcell/api/progress"
                    | "/workcell/api/complete"
                    | "/workcell/api/envelope"
            );
            if is_known_api {
                write_http_no_store(
                    &mut stream,
                    405,
                    "application/json",
                    r#"{"ok":false,"error":"method not allowed"}"#,
                    &format!("Allow: GET, POST, OPTIONS\r\n{cors_headers}"),
                )
                .await;
            } else {
                write_http_no_store(
                    &mut stream,
                    404,
                    "application/json",
                    r#"{"ok":false,"error":"unknown workcell api endpoint"}"#,
                    &cors_headers,
                )
                .await;
            }
            return Ok(());
        }
        if method == "GET" && (path == "/workcell" || path.starts_with("/workcell/")) {
            let focus_task_id = path
                .strip_prefix("/workcell/")
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                });
            let html = render_workcell_companion_html(focus_task_id, local_addr.port());
            write_http_no_store(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                &html,
                "X-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors 'none'\r\n",
            )
            .await;
            return Ok(());
        }
        write_http(
            &mut stream,
            405,
            "application/json",
            r#"{"error":"method not allowed"}"#,
            &format!("Allow: GET, POST, OPTIONS\r\n{cors_headers}"),
        )
        .await;
        return Ok(());
    }

    if method == "POST" && path == "/oauth/register" {
        let req_obj: tunnel_manager::OAuthClientRegistrationRequest =
            serde_json::from_slice(&body).unwrap_or_default();
        match tunnel_manager::build_dcr_response(&req_obj) {
            Ok(val) => {
                if let Some(cid) = val.get("client_id").and_then(Value::as_str) {
                    let secret_hash = val
                        .get("client_secret")
                        .and_then(Value::as_str)
                        .map(hash_oauth_secret);
                    if let Ok(mut g) = oauth_state.lock() {
                        g.insert_client(
                            cid.to_owned(),
                            RegisteredOAuthClient {
                                redirect_uris: req_obj.redirect_uris.clone(),
                                client_secret_hash: secret_hash,
                            },
                        );
                    }
                }
                write_http_no_store(&mut stream, 201, "application/json", &val.to_string(), &cors_headers)
                    .await;
            }
            Err(err) => {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": "invalid_client_metadata", "error_description": err})
                        .to_string(),
                    &cors_headers,
                )
                .await;
            }
        }
        return Ok(());
    }
    if method == "GET" && path == "/oauth/authorize" {
        match handle_oauth_authorize(&oauth_state, query) {
            Ok(loc) => write_http_redirect(&mut stream, &loc, &cors_headers).await,
            Err((code, desc)) => {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": code, "error_description": desc}).to_string(),
                    &cors_headers,
                )
                .await;
            }
        }
        return Ok(());
    }
    if method == "POST" && path == "/oauth/token" {
        let ct = headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("application/x-www-form-urlencoded");
        let auth_hdr = headers.get("authorization").map(String::as_str);
        match handle_oauth_token(&oauth_state, ct, auth_hdr, &body) {
            Ok(val) => {
                write_http_no_store(
                    &mut stream,
                    200,
                    "application/json",
                    &val.to_string(),
                    &cors_headers,
                )
                .await
            }
            Err((code, desc)) => {
                write_http_no_store(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": code, "error_description": desc}).to_string(),
                    &cors_headers,
                )
                .await;
            }
        }
        return Ok(());
    }

    let base_for_auth = cfg.public_base_url.as_deref().unwrap_or(&default_base);
    let resource_metadata_url = format!(
        "{}/.well-known/oauth-protected-resource",
        base_for_auth.trim_end_matches('/')
    );

    if method == "DELETE" && matches!(path, "/mcp" | "/mcp/" | "/") {
        if !is_loopback_host {
            if let Err(msg) = verify_non_loopback_mcp_bearer(&headers, &cfg, &oauth_state) {
                write_http_unauthorized(
                    &mut stream,
                    &resource_metadata_url,
                    msg,
                    &cors_headers,
                )
                .await;
                return Ok(());
            }
        }
        write_http_empty(&mut stream, 204, &cors_headers).await;
        return Ok(());
    }

    if method == "GET" && matches!(path, "/mcp" | "/mcp/" | "/") {
        if !is_loopback_host {
            if let Err(msg) = verify_non_loopback_mcp_bearer(&headers, &cfg, &oauth_state) {
                write_http_unauthorized(
                    &mut stream,
                    &resource_metadata_url,
                    msg,
                    &cors_headers,
                )
                .await;
                return Ok(());
            }
        }
        let extra = format!("Allow: POST, DELETE, OPTIONS\r\n{cors_headers}");
        write_http(
            &mut stream,
            405,
            "application/json",
            r#"{"error":"use POST for stateless Streamable-HTTP MCP requests"}"#,
            &extra,
        )
        .await;
        return Ok(());
    }

    if method != "POST" || !matches!(path, "/mcp" | "/mcp/" | "/") {
        write_http(
            &mut stream,
            404,
            "application/json",
            r#"{"error":"not found"}"#,
            &cors_headers,
        )
        .await;
        return Ok(());
    }

    if !is_loopback_host {
        if let Err(msg) = verify_non_loopback_mcp_bearer(&headers, &cfg, &oauth_state) {
            write_http_unauthorized(
                &mut stream,
                &resource_metadata_url,
                msg,
                &cors_headers,
            )
            .await;
            return Ok(());
        }
    }

    let Ok(rpc) = serde_json::from_slice::<Value>(&body) else {
        write_http(
            &mut stream,
            400,
            "application/json",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#,
            &cors_headers,
        )
        .await;
        return Ok(());
    };

    let incoming_session = headers
        .get("mcp-session-id")
        .or_else(|| headers.get("x-session"))
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':')
                })
        });

    if is_jsonrpc_notification(&rpc) {
        let mut extra = cors_headers.clone();
        if let Some(sid) = incoming_session {
            extra.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        write_http_empty(&mut stream, 202, &extra).await;
        return Ok(());
    }

    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    let rpc_method = rpc.get("method").and_then(Value::as_str).unwrap_or("");
    let params = rpc.get("params").cloned().unwrap_or_else(|| json!({}));

    if let Some(static_resp) = handle_static_mcp_method(&id, rpc_method, &params) {
        let mut extra = cors_headers.clone();
        if matches!(rpc_method, "initialize" | "server/discover") {
            let negotiated = static_resp
                .pointer("/result/protocolVersion")
                .and_then(Value::as_str)
                .and_then(sanitize_mcp_protocol_version)
                .unwrap_or(if rpc_method == "server/discover" {
                    MCP_VERSION_2026
                } else {
                    MCP_VERSION_2025
                });
            extra.push_str(&format!("MCP-Protocol-Version: {negotiated}\r\n"));
            if let Some(sid) = incoming_session {
                extra.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
            } else if let Ok(new_sid) = tunnel_manager::random_oauth_token("ap_sess", 16) {
                extra.push_str(&format!("Mcp-Session-Id: {new_sid}\r\n"));
            }
        } else if let Some(sid) = incoming_session {
            extra.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        write_http(
            &mut stream,
            200,
            "application/json",
            &static_resp.to_string(),
            &extra,
        )
        .await;
        return Ok(());
    }

    if rpc_method == "tools/call" {
        let bearer = headers
            .get("authorization")
            .and_then(|v| {
                let (scheme, tok) = v.split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then(|| tok.trim())
            })
            .unwrap_or("");
        if bearer.is_empty() {
            write_http_unauthorized(
                &mut stream,
                &resource_metadata_url,
                "missing bearer token",
                &cors_headers,
            )
            .await;
            return Ok(());
        }

        let is_bootstrap = cfg
            .bootstrap_bearer_token
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_some_and(|expected| ct_eq_str(expected, bearer));
        let now_ms = now_epoch_ms();
        let is_oauth = oauth_state
            .lock()
            .ok()
            .and_then(|mut g| g.validate_access_token(bearer, now_ms))
            .is_some();
        let gateway_verified = is_oauth || is_bootstrap;
        if !gateway_verified && !bearer.starts_with("ap_lease_") {
            write_http_unauthorized(
                &mut stream,
                &resource_metadata_url,
                "invalid or expired bearer token",
                &cors_headers,
            )
            .await;
            return Ok(());
        }

        let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

        let mut is_unknown_tool = false;
        let resp_val = match tool_name {
            "personas_claim_delegated_task" | "personas_claim_task" => {
                handle_claim_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_consult_persona" => {
                handle_consult_tool(
                    &cfg.workspace_root,
                    bearer,
                    gateway_verified,
                    &args,
                    &mut consult_rx,
                )
                .await
            }
            "personas_poll_consultation" => {
                handle_poll_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_report_progress" => {
                handle_report_progress_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_complete_task" => {
                handle_complete_task_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_workspace_list" => {
                handle_workspace_list_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_workspace_search" => {
                handle_workspace_search_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_workspace_read" => {
                handle_workspace_read_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            _ => {
                is_unknown_tool = true;
                Err(format!("unknown MCP tool '{tool_name}'"))
            }
        };

        if let Ok(ref payload) = resp_val {
            match tool_name {
                "personas_claim_delegated_task" | "personas_claim_task" => {
                    if let Some(tid) = payload
                        .get("task_id")
                        .and_then(Value::as_str)
                        .or_else(|| args.get("task_id").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                    {
                        record_browser_acp_event(
                            &cfg.workspace_root,
                            tid,
                            "session_claimed",
                            Some(format!("MCP tool {tool_name} claimed task")),
                            None,
                            None,
                            Some(tool_name.to_owned()),
                            Some("running".to_owned()),
                            Some(payload.clone()),
                        );
                    }
                }
                "personas_report_progress" => {
                    if let Some(tid) = payload
                        .get("task_id")
                        .and_then(Value::as_str)
                        .or_else(|| args.get("task_id").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                    {
                        let milestone = payload
                            .get("milestone")
                            .and_then(Value::as_str)
                            .or_else(|| args.get("milestone").and_then(Value::as_str))
                            .map(ToOwned::to_owned);
                        record_browser_acp_event(
                            &cfg.workspace_root,
                            tid,
                            "tool_call_update",
                            milestone,
                            None,
                            None,
                            Some(tool_name.to_owned()),
                            Some("in_progress".to_owned()),
                            Some(payload.clone()),
                        );
                    }
                }
                "personas_consult_persona" => {
                    if let Some(tid) = args
                        .get("task_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let q = args
                            .get("question")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        let st = payload
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("pending")
                            .to_owned();
                        record_browser_acp_event(
                            &cfg.workspace_root,
                            tid,
                            "tool_call_update",
                            q,
                            None,
                            None,
                            Some(tool_name.to_owned()),
                            Some(st),
                            Some(payload.clone()),
                        );
                    }
                }
                "personas_complete_task" => {
                    if let Some(tid) = payload
                        .get("task_id")
                        .and_then(Value::as_str)
                        .or_else(|| args.get("task_id").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                    {
                        let summary = args
                            .get("summary")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        record_browser_acp_event(
                            &cfg.workspace_root,
                            tid,
                            "task_completed",
                            summary,
                            None,
                            None,
                            Some(tool_name.to_owned()),
                            Some("completed".to_owned()),
                            Some(payload.clone()),
                        );
                    }
                }
                _ => {}
            }
        }

        let envelope = match resp_val {
            Ok(payload) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "content": [{ "type": "text", "text": payload.to_string() }]
                }
            }),
            Err(err) if is_unknown_tool => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": err }
            }),
            Err(err) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "isError": true,
                    "content": [{ "type": "text", "text": err }]
                }
            }),
        };
        let mut extra = cors_headers.clone();
        if let Some(proto) = validated_mcp_proto.as_deref() {
            extra.push_str(&format!("MCP-Protocol-Version: {proto}\r\n"));
        }
        if let Some(sid) = incoming_session {
            extra.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        write_http(
            &mut stream,
            200,
            "application/json",
            &envelope.to_string(),
            &extra,
        )
        .await;
        return Ok(());
    }

    write_http(
        &mut stream,
        200,
        "application/json",
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {rpc_method}") }
        })
        .to_string(),
        &cors_headers,
    )
    .await;
    Ok(())
}

fn parse_oauth_params(s: &str) -> BTreeMap<String, String> {
    form_urlencoded::parse(s.as_bytes()).into_owned().collect()
}

fn parse_token_request_body(content_type: &str, body: &[u8]) -> Result<BTreeMap<String, String>, String> {
    if content_type.to_ascii_lowercase().contains("application/json") {
        let val: Value = serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
        let obj = val.as_object().ok_or_else(|| "expected JSON object".to_owned())?;
        let mut map = BTreeMap::new();
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_owned());
            }
        }
        Ok(map)
    } else {
        let text = std::str::from_utf8(body).map_err(|_| "UTF-8 body required".to_owned())?;
        Ok(parse_oauth_params(text))
    }
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn handle_oauth_authorize(
    oauth_state: &Arc<Mutex<OAuthState>>,
    query: &str,
) -> Result<String, (&'static str, String)> {
    let params = parse_oauth_params(query);
    if params.get("response_type").map(String::as_str) != Some("code") {
        return Err(("unsupported_response_type", "response_type=code required".to_owned()));
    }
    let client_id = params
        .get("client_id")
        .filter(|s| !s.is_empty())
        .ok_or(("invalid_request", "missing client_id".to_owned()))?;
    let redirect_uri = params
        .get("redirect_uri")
        .filter(|s| !s.is_empty())
        .ok_or(("invalid_request", "missing redirect_uri".to_owned()))?;
    tunnel_manager::validate_redirect_uri(redirect_uri)
        .map_err(|e| ("invalid_request", e))?;
    let mut redirect_url = Url::parse(redirect_uri)
        .map_err(|_| ("invalid_request", "invalid redirect_uri".to_owned()))?;
    if params.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return Err(("invalid_request", "code_challenge_method=S256 required".to_owned()));
    }
    let code_challenge = params
        .get("code_challenge")
        .filter(|s| !s.is_empty())
        .ok_or(("invalid_request", "missing code_challenge".to_owned()))?;
    let scope = params
        .get("scope")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_OAUTH_SCOPE);

    let code = tunnel_manager::random_oauth_token("ap_code", 24)
        .map_err(|e| ("server_error", e))?;
    {
        let mut guard = oauth_state
            .lock()
            .map_err(|_| ("server_error", "lock poisoned".to_owned()))?;
        let now_ms = now_epoch_ms();
        guard.prune_expired(now_ms);
        let Some(client) = guard.clients.get(client_id) else {
            return Err(("unauthorized_client", "unregistered client_id".to_owned()));
        };
        if !client.redirect_uris.iter().any(|u| u == redirect_uri) {
            return Err(("invalid_request", "unregistered redirect_uri".to_owned()));
        }
        guard.insert_auth_code(
            &code,
            PendingAuthCode {
                client_id: client_id.clone(),
                redirect_uri: redirect_uri.clone(),
                code_challenge: code_challenge.clone(),
                scope: scope.to_owned(),
                expires_at_ms: now_ms + OAUTH_AUTH_CODE_TTL.as_millis() as i64,
            },
            now_ms,
        );
    }
    {
        let mut qp = redirect_url.query_pairs_mut();
        qp.append_pair("code", &code);
        if let Some(st) = params.get("state").filter(|s| !s.is_empty()) {
            qp.append_pair("state", st);
        }
    }
    Ok(redirect_url.to_string())
}

fn parse_basic_auth_header(
    auth_header: Option<&str>,
) -> Result<Option<(String, String)>, (&'static str, String)> {
    let Some(raw) = auth_header.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some((scheme, rest)) = raw.split_once(' ') else {
        return Ok(None);
    };
    if !scheme.eq_ignore_ascii_case("basic") {
        return Ok(None);
    }
    let b64 = rest.trim();
    if b64.is_empty() {
        return Err(("invalid_client", "empty Basic Authorization header".to_owned()));
    }
    use base64::Engine as _;
    let decoded_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| {
            (
                "invalid_client",
                "invalid base64 in Basic Authorization header".to_owned(),
            )
        })?;
    let decoded = String::from_utf8(decoded_bytes).map_err(|_| {
        (
            "invalid_client",
            "non-UTF-8 Basic Authorization header".to_owned(),
        )
    })?;
    let Some((raw_id, raw_secret)) = decoded.split_once(':') else {
        return Err((
            "invalid_client",
            "Basic Authorization missing ':' separator".to_owned(),
        ));
    };
    let decode_component = |s: &str| -> String {
        form_urlencoded::parse(format!("v={s}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_else(|| s.to_owned())
    };
    let client_id = decode_component(raw_id);
    let client_secret = decode_component(raw_secret);
    if client_id.is_empty() {
        return Err((
            "invalid_client",
            "Basic Authorization missing client_id".to_owned(),
        ));
    }
    Ok(Some((client_id, client_secret)))
}

fn verify_non_loopback_mcp_bearer(
    headers: &BTreeMap<String, String>,
    cfg: &McpGatewayConfig,
    oauth_state: &Arc<Mutex<OAuthState>>,
) -> Result<(), &'static str> {
    let bearer = headers
        .get("authorization")
        .and_then(|v| {
            let (scheme, tok) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| tok.trim())
        })
        .unwrap_or("");
    if bearer.is_empty() {
        return Err("missing bearer token");
    }
    let is_bootstrap = cfg
        .bootstrap_bearer_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .is_some_and(|expected| ct_eq_str(expected, bearer));
    if is_bootstrap {
        return Ok(());
    }
    let now_ms = now_epoch_ms();
    let is_oauth = oauth_state
        .lock()
        .ok()
        .and_then(|mut g| g.validate_access_token(bearer, now_ms))
        .is_some();
    if is_oauth {
        return Ok(());
    }
    if bearer.starts_with("ap_lease_") {
        let token_hash = workcell::hash_lease_token(bearer);
        let now_s = crate::neural::now();
        if let Ok(store) = Store::open_lightweight(&cfg.workspace_root) {
            let valid: Option<i64> = rusqlite::OptionalExtension::optional(store.db.query_row(
                "SELECT 1 FROM delegated_tasks
                 WHERE lease_token_hash = ?1
                   AND status IN ('queued', 'running', 'waiting_consultation')
                   AND lease_expires_at >= ?2
                 LIMIT 1",
                rusqlite::params![token_hash, now_s],
                |r| r.get(0),
            ))
            .ok()
            .flatten();
            if valid.is_some() {
                return Ok(());
            }
        }
    }
    Err("invalid or expired bearer token")
}

fn workcell_origin_allowed(
    validated_origin: Option<&str>,
    port: u16,
    headers: &BTreeMap<String, String>,
    is_preflight: bool,
) -> bool {
    let Some(orig) = validated_origin else {
        return true;
    };
    let allowed_origins = [
        format!("http://127.0.0.1:{port}"),
        format!("http://[::1]:{port}"),
        format!("http://localhost:{port}"),
    ];
    if allowed_origins.iter().any(|a| orig.eq_ignore_ascii_case(a)) {
        return true;
    }
    if is_valid_chrome_extension_origin(orig) {
        let has_bridge_hdr = headers
            .get(BROWSER_BRIDGE_HEADER)
            .is_some_and(|v| v.trim().eq_ignore_ascii_case(BROWSER_BRIDGE_HEADER_VALUE));
        if has_bridge_hdr {
            return true;
        }
        if is_preflight {
            let requests_bridge_hdr = headers
                .get("access-control-request-headers")
                .is_some_and(|v| {
                    v.split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case(BROWSER_BRIDGE_HEADER))
                });
            if requests_bridge_hdr {
                return true;
            }
        }
    }
    false
}

fn handle_oauth_token(
    oauth_state: &Arc<Mutex<OAuthState>>,
    content_type: &str,
    auth_header: Option<&str>,
    body: &[u8],
) -> Result<Value, (&'static str, String)> {
    let mut params = parse_token_request_body(content_type, body)
        .map_err(|e| ("invalid_request", e))?;
    if let Some((basic_id, basic_secret)) = parse_basic_auth_header(auth_header)? {
        if let Some(body_id) = params.get("client_id").filter(|s| !s.is_empty()) {
            if !ct_eq_str(body_id, &basic_id) {
                return Err((
                    "invalid_request",
                    "conflicting client_id in Authorization header and body".to_owned(),
                ));
            }
        }
        params.insert("client_id".to_owned(), basic_id);
        if !basic_secret.is_empty() {
            if let Some(body_sec) = params.get("client_secret").filter(|s| !s.is_empty()) {
                if !ct_eq_str(body_sec, &basic_secret) {
                    return Err((
                        "invalid_request",
                        "conflicting client_secret in Authorization header and body".to_owned(),
                    ));
                }
            }
            params.insert("client_secret".to_owned(), basic_secret);
        }
    }
    match params.get("grant_type").map(String::as_str).unwrap_or("") {
        "authorization_code" => {
            let code = params.get("code").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing code".to_owned()))?;
            let verifier = params.get("code_verifier").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing code_verifier".to_owned()))?;
            let redirect_uri = params.get("redirect_uri").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing redirect_uri".to_owned()))?;
            let client_id = params.get("client_id").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing client_id".to_owned()))?;

            let mut guard = oauth_state.lock().map_err(|_| ("server_error", "lock poisoned".to_owned()))?;
            let now_ms = now_epoch_ms();
            let pending = guard
                .take_auth_code(code, now_ms)
                .ok_or(("invalid_grant", "unknown or expired code".to_owned()))?;
            if pending.expires_at_ms <= now_ms
                || !ct_eq_str(&pending.client_id, client_id)
                || &pending.redirect_uri != redirect_uri
            {
                return Err(("invalid_grant", "authorization code validation failed".to_owned()));
            }
            let Some(client) = guard.clients.get(client_id) else {
                return Err(("invalid_client", "unregistered client_id".to_owned()));
            };
            if let Some(sec_hash) = client.client_secret_hash {
                let pres = params.get("client_secret").map(String::as_str).unwrap_or("");
                if pres.is_empty() || !ct_eq_bytes(&sec_hash, &hash_oauth_secret(pres)) {
                    return Err(("invalid_client", "invalid client_secret".to_owned()));
                }
            }
            if !tunnel_manager::verify_pkce_s256(verifier, &pending.code_challenge) {
                return Err(("invalid_grant", "PKCE S256 verification failed".to_owned()));
            }
            let access = tunnel_manager::random_oauth_token("ap_oauth", 32).map_err(|e| ("server_error", e))?;
            let refresh = tunnel_manager::random_oauth_token("ap_refresh", 32).map_err(|e| ("server_error", e))?;
            guard.insert_access_token(
                &access,
                IssuedOAuthToken {
                    client_id: pending.client_id.clone(),
                    scope: pending.scope.clone(),
                    expires_at_ms: now_ms + OAUTH_ACCESS_TOKEN_TTL.as_millis() as i64,
                },
                now_ms,
            );
            guard.insert_refresh_token(
                &refresh,
                IssuedOAuthToken {
                    client_id: pending.client_id,
                    scope: pending.scope.clone(),
                    expires_at_ms: now_ms + (30 * 86_400_i64 * 1000),
                },
                now_ms,
            );
            Ok(tunnel_manager::build_token_response(
                &access,
                Some(&refresh),
                OAUTH_ACCESS_TOKEN_TTL.as_secs(),
                &pending.scope,
            ))
        }
        "refresh_token" => {
            let rt = params.get("refresh_token").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing refresh_token".to_owned()))?;
            let mut guard = oauth_state.lock().map_err(|_| ("server_error", "lock poisoned".to_owned()))?;
            let now_ms = now_epoch_ms();
            let prev = guard
                .take_refresh_token(rt, now_ms)
                .ok_or(("invalid_grant", "unknown refresh_token".to_owned()))?;
            if prev.expires_at_ms <= now_ms {
                return Err(("invalid_grant", "refresh_token expired".to_owned()));
            }
            if let Some(req_cid) = params.get("client_id").filter(|s| !s.is_empty()) {
                if !ct_eq_str(&prev.client_id, req_cid) {
                    return Err(("invalid_grant", "refresh_token client_id mismatch".to_owned()));
                }
            }
            let Some(client) = guard.clients.get(&prev.client_id) else {
                return Err(("invalid_client", "unregistered client_id".to_owned()));
            };
            if let Some(sec_hash) = client.client_secret_hash {
                let pres = params.get("client_secret").map(String::as_str).unwrap_or("");
                if pres.is_empty() || !ct_eq_bytes(&sec_hash, &hash_oauth_secret(pres)) {
                    return Err(("invalid_client", "invalid client_secret".to_owned()));
                }
            }
            let access = tunnel_manager::random_oauth_token("ap_oauth", 32).map_err(|e| ("server_error", e))?;
            let new_rt = tunnel_manager::random_oauth_token("ap_refresh", 32).map_err(|e| ("server_error", e))?;
            guard.insert_access_token(
                &access,
                IssuedOAuthToken {
                    client_id: prev.client_id.clone(),
                    scope: prev.scope.clone(),
                    expires_at_ms: now_ms + OAUTH_ACCESS_TOKEN_TTL.as_millis() as i64,
                },
                now_ms,
            );
            guard.insert_refresh_token(
                &new_rt,
                IssuedOAuthToken {
                    client_id: prev.client_id,
                    scope: prev.scope.clone(),
                    expires_at_ms: now_ms + (30 * 86_400_i64 * 1000),
                },
                now_ms,
            );
            Ok(tunnel_manager::build_token_response(
                &access,
                Some(&new_rt),
                OAUTH_ACCESS_TOKEN_TTL.as_secs(),
                &prev.scope,
            ))
        }
        other => Err(("unsupported_grant_type", format!("unsupported grant_type '{other}'"))),
    }
}

async fn handle_consult_tool(
    workspace_root: &Path,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
    consult_rx: &mut watch::Receiver<u64>,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str).ok_or_else(|| "missing task_id".to_owned())?;
    let explicit_target = args
        .get("target_persona")
        .or_else(|| args.get("target_actor"))
        .or_else(|| args.get("actor"))
        .or_else(|| args.get("persona"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let question = args.get("question").and_then(Value::as_str).ok_or_else(|| "missing question".to_owned())?;
    let options: Vec<String> = args
        .get("options")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(ToOwned::to_owned)).collect())
        .unwrap_or_default();

    let mut store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let resolved_target: String = match explicit_target {
        Some(t) => t.to_owned(),
        None => store
            .db
            .query_row(
                "SELECT actor FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![task_id],
                |r| r.get::<_, String>(0),
            )
            .map_err(|_| "missing target_persona (and task_id owner could not be resolved)".to_owned())?,
    };
    let (consultation_id, _seq) = store
        .transaction(|tx| {
            workcell::open_consultation_with_auth(
                tx,
                task_id,
                lease_token,
                gateway_verified,
                &resolved_target,
                question,
                &options,
            )
        })
        .map_err(|e| e.to_string())?;
    let surface: String = store
        .db
        .query_row(
            "SELECT surface FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "workcell".to_owned());
    let prev = crate::neural::live::read_workcell(workspace_root, task_id);
    let prev_bytes = prev.as_ref().map_or(0, |p| p.stream_bytes);
    let prev_reasoning = prev.and_then(|p| p.live_reasoning);
    let preview = format!("Consulting {resolved_target}: {question}");
    crate::neural::live::write_workcell_progress(
        workspace_root,
        task_id,
        &surface,
        prev_bytes.saturating_add(preview.len() as u64).max(1),
        Some(preview),
        prev_reasoning,
        Some(crate::neural::live::LivePreviewKind::Decision),
    );
    crate::neural::runner::notify_workspace_wakeup(workspace_root);

    let _ = consult_rx.borrow_and_update();
    let deadline = tokio::time::Instant::now() + CONSULTATION_WAIT_BOUND;
    loop {
        if let Ok(view) = workcell::poll_consultation(&store.db, &consultation_id) {
            if matches!(view.status.as_str(), "completed" | "expired") {
                return serde_json::to_value(view).map_err(|e| e.to_string());
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            let view = workcell::poll_consultation(&store.db, &consultation_id).map_err(|e| e.to_string())?;
            return serde_json::to_value(view).map_err(|e| e.to_string());
        }
        let remaining = deadline.saturating_duration_since(now);
        let _ = tokio::time::timeout(remaining.min(Duration::from_millis(500)), consult_rx.changed()).await;
    }
}

fn handle_poll_tool(
    workspace_root: &Path,
    bearer: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let cid = args.get("consultation_id").and_then(Value::as_str).ok_or_else(|| "missing consultation_id".to_owned())?;
    let store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    workcell::verify_consultation_auth(&store.db, cid, bearer, gateway_verified).map_err(|e| e.to_string())?;
    let view = workcell::poll_consultation(&store.db, cid).map_err(|e| e.to_string())?;
    serde_json::to_value(view).map_err(|e| e.to_string())
}

fn handle_claim_tool(
    workspace_root: &Path,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str);
    let mut store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let view = store
        .transaction(|tx| workcell::claim_task_with_auth(tx, task_id, lease_token, gateway_verified))
        .map_err(|e| e.to_string())?;
    let prev = crate::neural::live::read_workcell(workspace_root, &view.task_id);
    let prev_bytes = prev.as_ref().map_or(0, |p| p.stream_bytes);
    let prev_reasoning = prev.and_then(|p| p.live_reasoning);
    let preview = format!("Claimed delegated task ({}) · executing…", view.surface);
    crate::neural::live::write_workcell_progress(
        workspace_root,
        &view.task_id,
        &view.surface,
        prev_bytes.max(preview.len() as u64),
        Some(preview),
        prev_reasoning,
        Some(crate::neural::live::LivePreviewKind::Decision),
    );
    serde_json::to_value(view).map_err(|e| e.to_string())
}

fn handle_report_progress_tool(
    workspace_root: &Path,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str).ok_or_else(|| "missing task_id".to_owned())?;
    let milestone = args
        .get("milestone")
        .or_else(|| args.get("summary"))
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .ok_or_else(|| "missing milestone".to_owned())?;
    let mut store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let receipt = store
        .transaction(|tx| {
            workcell::report_task_progress_with_auth(
                tx,
                task_id,
                lease_token,
                gateway_verified,
                milestone,
            )
        })
        .map_err(|e| e.to_string())?;
    let surface: String = store
        .db
        .query_row(
            "SELECT surface FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![&receipt.task_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "workcell".to_owned());
    let prev = crate::neural::live::read_workcell(workspace_root, &receipt.task_id);
    let prev_bytes = prev.as_ref().map_or(0, |p| p.stream_bytes);
    let prev_reasoning = prev.and_then(|p| p.live_reasoning);
    crate::neural::live::write_workcell_progress(
        workspace_root,
        &receipt.task_id,
        &surface,
        prev_bytes.saturating_add(receipt.milestone.len() as u64).max(1),
        Some(receipt.milestone.clone()),
        prev_reasoning,
        Some(crate::neural::live::LivePreviewKind::Decision),
    );
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

fn handle_complete_task_tool(
    workspace_root: &Path,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str).ok_or_else(|| "missing task_id".to_owned())?;
    let summary = args.get("summary").and_then(Value::as_str).ok_or_else(|| "missing summary".to_owned())?;
    let artifacts: Vec<Value> = args
        .get("artifacts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let receipt = store
        .transaction(|tx| {
            workcell::complete_task_via_mcp_with_auth(
                tx,
                task_id,
                lease_token,
                gateway_verified,
                summary,
                &artifacts,
            )
        })
        .map_err(|e| e.to_string())?;
    workcell::signal_workcell_completed(&receipt.task_id);
    clear_browser_task_runtime_state(workspace_root, &receipt.task_id);
    {
        let _stream_guard = BROWSER_STREAM_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::neural::live::remove_workcell(workspace_root, &receipt.task_id);
    }
    crate::neural::runner::notify_workspace_wakeup(workspace_root);
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

fn is_loopback_host_header(host: Option<&str>) -> bool {
    let Some(host_val) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let host_no_port = if let Some(after_open) = host_val.strip_prefix('[') {
        let Some((ipv6, rest)) = after_open.split_once(']') else {
            return false;
        };
        if !rest.is_empty() {
            let Some(p) = rest.strip_prefix(':') else {
                return false;
            };
            if p.parse::<u16>().is_err() {
                return false;
            }
        }
        ipv6
    } else if let Some((h, p)) = host_val.split_once(':') {
        if p.contains(':') || p.parse::<u16>().is_err() {
            return false;
        }
        h
    } else {
        host_val
    };
    host_no_port == "127.0.0.1"
        || host_no_port == "::1"
        || host_no_port.eq_ignore_ascii_case("localhost")
}

fn format_cors_headers(origin: Option<&str>, allow_pna: bool, is_preflight: bool) -> String {
    let Some(orig) = origin.filter(|s| !s.is_empty() && !contains_http_control_char(s, false)) else {
        return String::new();
    };
    let vary = if is_preflight {
        "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network, Access-Control-Request-Local-Network"
    } else {
        "Origin"
    };
    let mut out = format!(
        "Access-Control-Allow-Origin: {orig}\r\n\
         Vary: {vary}\r\n\
         Access-Control-Expose-Headers: WWW-Authenticate, Mcp-Session-Id, MCP-Protocol-Version\r\n"
    );
    if is_preflight {
        out.push_str(
            "Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\n\
             Access-Control-Allow-Headers: Authorization, Content-Type, Accept, MCP-Protocol-Version, Mcp-Session-Id, Mcp-Method, Mcp-Name, X-AI-Personas-Bridge, X-Session, Last-Event-ID, Cache-Control, Pragma\r\n\
             Access-Control-Max-Age: 600\r\n",
        );
        if allow_pna {
            out.push_str("Access-Control-Allow-Private-Network: true\r\n");
        }
    }
    out
}

fn mode_for_browser_surface(surface: &str, explicit_mode: Option<&str>) -> String {
    if let Some(m) = explicit_mode.map(str::trim).filter(|s| !s.is_empty()) {
        return m.to_ascii_lowercase();
    }
    web_handoff::SurfaceTarget::from_surface_str(surface)
        .map(|s| s.default_mode().to_owned())
        .unwrap_or_else(|| "task".to_owned())
}

fn resolve_chrome_extension_browser_target<'a>(
    surface: &'a str,
    execution_surface: Option<&'a str>,
    execution_transport: Option<&str>,
) -> Option<(&'a str, web_handoff::SurfaceTarget)> {
    if let Some(transport) = execution_transport.map(str::trim).filter(|s| !s.is_empty()) {
        if !transport.eq_ignore_ascii_case("chrome_extension") {
            return None;
        }
    }
    if let Some(exec_surface) = execution_surface.map(str::trim).filter(|s| !s.is_empty()) {
        return web_handoff::SurfaceTarget::from_surface_str(exec_surface)
            .map(|target| (exec_surface, target));
    }
    let clean_surface = surface.trim();
    web_handoff::SurfaceTarget::from_surface_str(clean_surface)
        .map(|target| (clean_surface, target))
}

fn is_terminal_browser_session_phase(phase: &str) -> bool {
    let p = phase.trim().to_ascii_lowercase();
    matches!(
        p.as_str(),
        "completed"
            | "cancelled"
            | "failed"
            | "error"
            | "handed_off"
            | "standby"
            | "ready"
            | "connected"
            | "idle"
            | "paused_cooldown"
            | "tool:personas_complete_task"
    )
}

fn parse_incoming_active_sessions(payload: &Value) -> Option<Vec<BrowserAcpSessionInfo>> {
    payload
        .get("active_sessions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect()
        })
}

fn filter_active_browser_sessions(
    workspace_root: &Path,
    sessions: Vec<BrowserAcpSessionInfo>,
) -> Vec<BrowserAcpSessionInfo> {
    let store = Store::open_lightweight(workspace_root).ok();
    sessions
        .into_iter()
        .filter(|sess| {
            if is_terminal_browser_session_phase(&sess.phase) {
                return false;
            }
            let tid = sess.task_id.trim();
            if tid.is_empty() {
                return false;
            }
            if let Some(ref st) = store {
                match rusqlite::OptionalExtension::optional(st.db.query_row(
                    "SELECT status FROM delegated_tasks WHERE task_id = ?1",
                    rusqlite::params![tid],
                    |r| r.get::<_, String>(0),
                )) {
                    Ok(Some(status)) => {
                        if !matches!(
                            status.as_str(),
                            "queued" | "running" | "waiting_consultation"
                        ) {
                            return false;
                        }
                    }
                    Ok(None) => return false,
                    Err(_) => {}
                }
            }
            true
        })
        .collect()
}

pub fn count_active_browser_tasks(workspace_root: &Path) -> (usize, usize) {
    let Ok(store) = Store::open_lightweight(workspace_root) else {
        return (0, 0);
    };
    let has_exec = Store::delegated_tasks_has_execution_columns(&store.db);
    let sql = if has_exec {
        "SELECT surface, status, lease_expires_at, execution_surface, execution_transport
         FROM delegated_tasks
         WHERE status IN ('queued', 'running', 'waiting_consultation')"
    } else {
        "SELECT surface, status, lease_expires_at, NULL, NULL
         FROM delegated_tasks
         WHERE status IN ('queued', 'running', 'waiting_consultation')"
    };
    let Ok(mut stmt) = store.db.prepare(sql) else {
        return (0, 0);
    };
    let now_s = crate::neural::now();
    let mut queued_count = 0usize;
    let mut running_count = 0usize;
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    }) {
        for row in rows.flatten() {
            let (surface, status, lease_exp, exec_surface, exec_transport) = row;
            if lease_exp > 0 && now_s > lease_exp {
                continue;
            }
            if resolve_chrome_extension_browser_target(
                &surface,
                exec_surface.as_deref(),
                exec_transport.as_deref(),
            )
            .is_none()
            {
                continue;
            }
            if status == "queued" {
                queued_count = queued_count.saturating_add(1);
            } else if matches!(status.as_str(), "running" | "waiting_consultation") {
                running_count = running_count.saturating_add(1);
            }
        }
    }
    (queued_count, running_count)
}

fn update_browser_bridge_heartbeat(workspace_root: &Path, payload: &Value) -> BrowserBridgeStatus {
    let key = canonical_workspace_key(workspace_root);
    let now_s = crate::neural::now();
    let heartbeat_started = std::time::Instant::now();
    let filtered_sessions = parse_incoming_active_sessions(payload)
        .map(|incoming| filter_active_browser_sessions(workspace_root, incoming));
    let explicit_plan = payload
        .get("detected_plan")
        .and_then(Value::as_str)
        .and_then(normalize_detected_browser_plan);
    let incoming_model = payload
        .get("detected_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let signed_in_ready = payload
        .get("signed_in_ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let incoming_tabs = payload
        .get("active_gemini_tabs")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let map = BROWSER_BRIDGE_STATES.get_or_init(|| Mutex::new(BTreeMap::new()));
    let (snapshot, meaningful_change, should_persist, should_sync_fabric_plan, auto_cleared_fabric_signin) = {
        let Ok(mut guard) = map.lock() else {
            return BrowserBridgeStatus::default();
        };
        let rt = guard.entry(key.clone()).or_default();
        hydrate_browser_bridge_runtime(rt, &key);
        rt.active_claims.retain(|_, claim| {
            now_s.saturating_sub(claim.claimed_at_unix) <= ACTIVE_BROWSER_CLAIM_TTL_SECS
        });
        let now_inst = std::time::Instant::now();
        rt.recently_cleared_tasks.retain(|_, cleared_at| {
            now_inst.saturating_duration_since(*cleared_at) < RECENTLY_CLEARED_TASK_RETENTION
        });
        let prev_connected = rt.status.connected;
        let prev_bridge_id = rt.status.bridge_id.clone();
        let prev_browser = rt.status.browser.clone();
        let prev_ext_ver = rt.status.extension_version.clone();
        let prev_tabs = rt.status.active_gemini_tabs;
        let prev_model = rt.status.detected_model.clone();
        let prev_sessions = rt.status.active_sessions.clone();
        let prev_cb_until = rt.status.circuit_breaker_until_unix;
        rt.status.connected = true;
        rt.status.last_heartbeat_unix = now_s;
        if let Some(v) = payload.get("bridge_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            rt.status.bridge_id = Some(v.to_owned());
        }
        if let Some(v) = payload.get("browser").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            rt.status.browser = Some(v.to_owned());
        }
        if let Some(v) = payload.get("extension_version").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            rt.status.extension_version = Some(v.to_owned());
        }
        if let Some(n) = payload.get("active_gemini_tabs").and_then(Value::as_u64) {
            rt.status.active_gemini_tabs = n as usize;
        }
        // Auto-recover strictly from routine Google sign-in pauses once a live Gemini tab
        // confirms `signed_in_ready: true` (never auto-clears genuine abuse/CAPTCHA/lock breakers).
        let mut auto_cleared_fabric_signin = false;
        let effective_tabs = incoming_tabs.max(rt.status.active_gemini_tabs);
        if signed_in_ready && effective_tabs > 0 {
            let local_cb_active = rt.status.circuit_breaker_until_unix > now_s;
            let local_cb_is_signin = local_cb_active
                && rt
                    .status
                    .circuit_breaker_reason
                    .as_deref()
                    .is_some_and(is_routine_signin_breaker_reason);
            let now_u = now_s.max(0) as u64;
            let fabric_cb = crate::fabric::FabricRegistry::open_default()
                .ok()
                .and_then(|reg| {
                    reg.active_surface_circuit_breaker("gemini_web_tasks", now_u)
                        .ok()
                        .flatten()
                });
            let fabric_cb_is_signin = fabric_cb
                .as_ref()
                .is_some_and(|cb| is_routine_signin_breaker_reason(&cb.reason));
            let fabric_cb_is_hard_abuse = fabric_cb.is_some() && !fabric_cb_is_signin;
            let local_cb_is_hard_abuse = local_cb_active && !local_cb_is_signin;

            if !fabric_cb_is_hard_abuse
                && !local_cb_is_hard_abuse
                && (local_cb_is_signin || fabric_cb_is_signin)
            {
                rt.status.circuit_breaker_until_unix = 0;
                rt.status.circuit_breaker_reason = None;
                rt.status.circuit_breaker_cleared_at_unix = now_s;
                auto_cleared_fabric_signin = true;
            }
        }
        let plan_changed =
            sync_browser_detected_plan(&mut rt.status, explicit_plan, incoming_model);
        let recently_cleared = &rt.recently_cleared_tasks;
        if let Some(mut sessions) = filtered_sessions {
            sessions.retain(|sess| {
                !is_task_recently_cleared(
                    recently_cleared,
                    &sess.task_id,
                    heartbeat_started,
                    now_inst,
                )
            });
            rt.status.active_sessions = sessions;
        } else {
            rt.status.active_sessions.retain(|sess| {
                !is_task_recently_cleared(
                    recently_cleared,
                    &sess.task_id,
                    heartbeat_started,
                    now_inst,
                )
            });
        }
        let changed = !prev_connected
            || rt.status.bridge_id != prev_bridge_id
            || rt.status.browser != prev_browser
            || rt.status.extension_version != prev_ext_ver
            || rt.status.active_gemini_tabs != prev_tabs
            || rt.status.detected_model != prev_model
            || rt.status.circuit_breaker_until_unix != prev_cb_until
            || auto_cleared_fabric_signin
            || plan_changed
            || rt.status.active_sessions != prev_sessions;
        let persist = changed || now_s.saturating_sub(rt.last_persisted_unix) >= 10;
        if persist {
            rt.last_persisted_unix = now_s;
        }
        let sync_fabric_plan =
            rt.status.detected_plan.is_some() && (plan_changed || explicit_plan.is_some());
        (
            rt.status.clone(),
            changed,
            persist,
            sync_fabric_plan,
            auto_cleared_fabric_signin,
        )
    };
    if auto_cleared_fabric_signin {
        if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
            let _ = reg.clear_surface_circuit_breaker("gemini_web_tasks");
        }
    }
    if should_sync_fabric_plan {
        if let Some(tier) = snapshot
            .detected_plan
            .as_deref()
            .and_then(browser_plan_tier_from_detected)
        {
            if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
                let _ = reg.record_detected_browser_plan(tier);
            }
        }
    }
    if should_persist {
        persist_browser_bridge_status(&key, &snapshot);
    }
    if meaningful_change {
        bump_browser_bridge_generation();
        crate::neural::live::notify_studio_wakeup(workspace_root);
    }
    snapshot
}

fn collect_terminal_session_tasks(
    workspace_root: &Path,
    active_sessions: &[BrowserAcpSessionInfo],
) -> Vec<Value> {
    if active_sessions.is_empty() {
        return Vec::new();
    }
    let Ok(store) = Store::open_lightweight(workspace_root) else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for sess in active_sessions {
        let tid = sess.task_id.trim();
        if tid.is_empty() || !seen.insert(tid.to_owned()) {
            continue;
        }
        if let Ok(Some(status)) = rusqlite::OptionalExtension::optional(store.db.query_row(
            "SELECT status FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![tid],
            |r| r.get::<_, String>(0),
        )) {
            if matches!(
                status.as_str(),
                "cancelled" | "failed" | "completed" | "uncertain"
            ) {
                out.push(json!({
                    "task_id": tid,
                    "status": status,
                }));
            }
        }
    }
    if !out.is_empty() {
        let key = canonical_workspace_key(workspace_root);
        if let Some(map) = BROWSER_BRIDGE_STATES.get() {
            if let Ok(mut guard) = map.lock() {
                if let Some(rt) = guard.get_mut(&key) {
                    for item in &out {
                        if let Some(tid) = item.get("task_id").and_then(Value::as_str) {
                            rt.active_claims.remove(tid);
                            rt.mark_task_cleared(tid);
                            rt.status
                                .active_sessions
                                .retain(|s| s.task_id.trim() != tid);
                        }
                    }
                }
            }
        }
    }
    out
}

fn collect_pending_browser_tasks(workspace_root: &Path) -> Result<Vec<Value>, String> {
    if browser_circuit_breaker_state(workspace_root).is_some() {
        return Ok(Vec::new());
    }
    let now_u = crate::fabric::now_unix_secs();
    let fabric_reg = crate::fabric::FabricRegistry::open_default().ok();
    let fabric_budget = if let Some(ref reg) = fabric_reg {
        if reg
            .active_surface_circuit_breaker("gemini_web_tasks", now_u)
            .ok()
            .flatten()
            .is_some()
        {
            return Ok(Vec::new());
        }
        match reg.browser_budget_snapshot(now_u) {
            Ok(snap) => {
                if snap.breaker_until_unix.is_some() {
                    return Ok(Vec::new());
                }
                Some(snap)
            }
            Err(_) => None,
        }
    } else {
        None
    };

    struct ActiveBrowserTaskRow {
        task_id: String,
        work: String,
        actor: String,
        invocation: String,
        surface: String,
        status: String,
        brief_digest: String,
        lease_expires_at: i64,
        revision: i64,
        created: i64,
        updated: i64,
        effective_model: Option<String>,
        effective_model_name: Option<String>,
        execution_surface: Option<String>,
        execution_transport: Option<String>,
        failover_reason: Option<String>,
    }

    let store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let now_s = crate::neural::now();
    let has_model_cols = Store::delegated_tasks_has_model_columns(&store.db);
    let has_exec_cols = Store::delegated_tasks_has_execution_columns(&store.db);
    let model_cols = if has_model_cols {
        "effective_model, effective_model_name"
    } else {
        "NULL, NULL"
    };
    let exec_cols = if has_exec_cols {
        "execution_surface, execution_transport, failover_reason"
    } else {
        "NULL, NULL, NULL"
    };
    let sql = format!(
        "SELECT task_id, work, actor, invocation, surface, status, brief_digest,
                lease_expires_at, revision, created, updated,
                {model_cols}, {exec_cols}
         FROM delegated_tasks
         WHERE status IN ('queued', 'running', 'waiting_consultation')
           AND (lease_expires_at = 0 OR lease_expires_at >= ?1)
         ORDER BY created ASC, task_id ASC"
    );
    let active_rows: Vec<ActiveBrowserTaskRow> = {
        let mut stmt = store.db.prepare(&sql).map_err(|e| e.to_string())?;
        let mapped = stmt
            .query_map(rusqlite::params![now_s], |r| {
                Ok(ActiveBrowserTaskRow {
                    task_id: r.get(0)?,
                    work: r.get(1)?,
                    actor: r.get(2)?,
                    invocation: r.get(3)?,
                    surface: r.get(4)?,
                    status: r.get(5)?,
                    brief_digest: r.get(6)?,
                    lease_expires_at: r.get(7)?,
                    revision: r.get(8)?,
                    created: r.get(9)?,
                    updated: r.get(10)?,
                    effective_model: r.get(11)?,
                    effective_model_name: r.get(12)?,
                    execution_surface: r.get(13)?,
                    execution_transport: r.get(14)?,
                    failover_reason: r.get(15)?,
                })
            })
            .map_err(|e| e.to_string())?;
        mapped
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?
    };

    let max_conc = browser_max_concurrency();
    let mut running_ext_count: usize = 0;
    let mut queued_candidates: Vec<(ActiveBrowserTaskRow, web_handoff::SurfaceTarget)> = Vec::new();

    for row in active_rows {
        if row.task_id.is_empty() {
            continue;
        }
        let Some((_, target)) = resolve_chrome_extension_browser_target(
            &row.surface,
            row.execution_surface.as_deref(),
            row.execution_transport.as_deref(),
        ) else {
            continue;
        };
        if matches!(row.status.as_str(), "running" | "waiting_consultation") {
            if row
                .execution_transport
                .as_deref()
                .map(str::trim)
                .is_some_and(|t| t.eq_ignore_ascii_case("chrome_extension"))
            {
                running_ext_count = running_ext_count.saturating_add(1);
            }
            continue;
        }
        queued_candidates.push((row, target));
    }

    let slots_free = max_conc.saturating_sub(running_ext_count);
    if slots_free == 0 || queued_candidates.is_empty() {
        return Ok(Vec::new());
    }

    // Oldest queued tasks first so dispatch order is FIFO within the safe concurrency bound.
    queued_candidates.sort_by(|a, b| a.0.created.cmp(&b.0.created).then_with(|| a.0.task_id.cmp(&b.0.task_id)));

    // Enforce persistent fabric.sqlite adaptive browser budget preset caps (up to the 15/hr & 75/day
    // hard ceiling) and jittered inter-task pacing, while allowing a task that was just accounted for
    // at actuation time (`record_browser_dispatch`) to be claimed immediately by the extension unless
    // an active post-completion cooldown/limit exists.
    let oldest_tid = queued_candidates[0].0.task_id.as_str();
    let already_accounted_for = fabric_reg.as_ref().is_some_and(|reg| {
        let latest_tid: Option<String> = rusqlite::OptionalExtension::optional(
            reg.db.query_row(
                "SELECT detail FROM surface_usage_events
                 WHERE surface = 'gemini_web_tasks' AND outcome = 'browser_dispatch'
                 ORDER BY event_id DESC LIMIT 1",
                [],
                |r| r.get::<_, Option<String>>(0),
            ),
        )
        .ok()
        .flatten()
        .flatten();
        if latest_tid.as_deref().map(str::trim) != Some(oldest_tid) {
            return false;
        }
        let has_active_quota_limit = reg
            .list_pools()
            .ok()
            .zip(reg.list_quota_windows().ok())
            .is_some_and(|(pools, windows)| {
                let matching: std::collections::BTreeSet<_> = pools
                    .into_iter()
                    .filter(|p| {
                        crate::fabric::PoolSurfaceKind::from_slug(&p.surface)
                            == Some(crate::fabric::PoolSurfaceKind::GeminiWebTasks)
                    })
                    .map(|p| p.pool_id)
                    .collect();
                windows.into_iter().any(|w| {
                    matching.contains(&w.pool_id)
                        && w.health.active_limit_until(now_u).is_some_and(|u| u > now_u)
                })
            });
        !has_active_quota_limit
    });

    if !already_accounted_for {
        if let Some(ref budget) = fabric_budget {
            if budget.hourly_used >= budget.hourly_cap || budget.daily_used >= budget.daily_cap {
                return Ok(Vec::new());
            }
            if budget.next_allowed_unix.is_some_and(|u| u > now_u) {
                return Ok(Vec::new());
            }
        }
        let local_cd = fabric_budget
            .as_ref()
            .map(|b| b.min_spacing_secs)
            .unwrap_or_else(|| workcell::browser_inter_task_cooldown_secs_in(fabric_reg.as_ref()));
        if local_cd > 0 && browser_cooldown_remaining_secs(workspace_root, local_cd) > 0 {
            return Ok(Vec::new());
        }
    }

    let mut out = Vec::with_capacity(slots_free.min(queued_candidates.len()));
    for (row, target) in queued_candidates.into_iter().take(slots_free) {
        let brief_obj: Option<Value> = rusqlite::OptionalExtension::optional(store.db.query_row(
            "SELECT bytes FROM objects WHERE digest = ?1",
            rusqlite::params![&row.brief_digest],
            |r| r.get::<_, Vec<u8>>(0),
        ))
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());

        let browser_surface = target.surface_key();
        let mode = mode_for_browser_surface(
            browser_surface,
            brief_obj
                .as_ref()
                .and_then(|v| v.get("mode").and_then(Value::as_str)),
        );
        let requested_model = brief_obj
            .as_ref()
            .and_then(|v| v.get("model").and_then(Value::as_str))
            .map(ToOwned::to_owned);
        let resolved_model = row.effective_model.clone().or_else(|| requested_model.clone());
        let brief = brief_obj
            .as_ref()
            .and_then(|v| v.get("brief").and_then(Value::as_str))
            .unwrap_or("");
        let expected_output = brief_obj
            .as_ref()
            .and_then(|v| v.get("expected_output").and_then(Value::as_str));
        let title = brief_obj.as_ref().and_then(|v| v.get("title")).cloned();
        let parent_task_id = brief_obj
            .as_ref()
            .and_then(|v| v.get("parent_task_id"))
            .cloned();
        let bootstrap = web_handoff::format_browser_acp_bootstrap_prompt(
            &row.task_id,
            &row.actor,
            browser_surface,
            &mode,
            resolved_model.as_deref(),
            &[],
            brief,
            expected_output,
        );
        let atomic_prompt = web_handoff::format_atomic_prompt_with_mode(
            &row.task_id,
            &mode,
            resolved_model.as_deref(),
        );
        out.push(json!({
            "task_id": row.task_id,
            "work": row.work,
            "actor": row.actor,
            "invocation": row.invocation,
            "surface": browser_surface,
            "requested_surface": row.surface,
            "execution_surface": browser_surface,
            "execution_transport": "chrome_extension",
            "failover_reason": row.failover_reason,
            "mode": mode,
            "requested_model": requested_model,
            "effective_model": resolved_model,
            "effective_model_name": row.effective_model_name,
            "model": resolved_model,
            "title": title,
            "parent_task_id": parent_task_id,
            "status": row.status,
            "lease_expires_at": row.lease_expires_at,
            "revision": row.revision,
            "brief_reference": format!("object:{}", row.brief_digest),
            "brief": brief,
            "expected_output": expected_output,
            "created": row.created,
            "updated": row.updated,
            "target_url": target.url(),
            "atomic_prompt": atomic_prompt,
            "acp_bootstrap_prompt": bootstrap,
        }));
    }
    Ok(out)
}

fn handle_browser_claim(
    workspace_root: &Path,
    port: u16,
    payload: &Value,
) -> Result<Value, BrowserApiError> {
    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BrowserApiError::bad_request("missing task_id"))?;

    // Reject browser claims immediately with HTTP 429 while a local or fabric circuit breaker is
    // open, closing the <4s race window between a breaker trip and the next extension heartbeat.
    if let Some((until_unix, reason)) = browser_circuit_breaker_state(workspace_root) {
        return Err(BrowserApiError::circuit_breaker_open(until_unix, reason));
    }
    let now_u = crate::fabric::now_unix_secs();
    if let Some(cb) = crate::fabric::FabricRegistry::open_default()
        .ok()
        .and_then(|r| {
            r.active_surface_circuit_breaker(
                crate::fabric::PoolSurfaceKind::GeminiWebTasks.surface_slug(),
                now_u,
            )
            .ok()
            .flatten()
        })
    {
        let until_unix = if cb.requires_manual_reset && cb.reset_at_unix <= now_u {
            now_u.saturating_add(60).min(i64::MAX as u64) as i64
        } else {
            cb.reset_at_unix.min(i64::MAX as u64) as i64
        };
        let reason = if cb.reason.trim().is_empty() {
            DEFAULT_BROWSER_CIRCUIT_BREAKER_REASON.to_owned()
        } else {
            cb.reason
        };
        return Err(BrowserApiError::circuit_breaker_open(until_unix, reason));
    }
    let claimant_id = payload
        .get("claimant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let handoff_from_claimant_id = payload
        .get("handoff_from_claimant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let lease = resolve_companion_lease_token(workspace_root, task_id, payload)
        .map_err(BrowserApiError::bad_request)?;

    let model_id = payload
        .get("model_id")
        .or_else(|| payload.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let model_name = payload
        .get("model_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let detected_model = {
        let dm = payload
            .get("detected_model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (dm, model_name.as_deref()) {
            (Some(d), Some(m)) => {
                if is_generic_browser_model(d) && !is_generic_browser_model(m) {
                    Some(m.to_owned())
                } else {
                    Some(d.to_owned())
                }
            }
            (Some(d), None) => Some(d.to_owned()),
            (None, Some(m)) => Some(m.to_owned()),
            (None, None) => None,
        }
    };
    let detected_plan = payload
        .get("detected_plan")
        .and_then(Value::as_str)
        .and_then(normalize_detected_browser_plan);

    let _claim_guard = BROWSER_CLAIM_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let mut st = Store::open_lightweight(workspace_root)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    let tx = st
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    workcell::verify_active_task_lease(&tx, task_id, &lease)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    let has_exec_cols = Store::delegated_tasks_has_execution_columns(&tx);
    let existing_row: Option<(String, Option<String>, Option<String>)> = if has_exec_cols {
        rusqlite::OptionalExtension::optional(tx.query_row(
            "SELECT status, execution_surface, execution_transport FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ))
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?
    } else {
        rusqlite::OptionalExtension::optional(tx.query_row(
            "SELECT status, NULL, NULL FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ))
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?
    };
    let Some((current_status, current_exec_surface, current_transport)) = existing_row else {
        return Err(BrowserApiError::bad_request(format!(
            "unknown delegated task '{task_id}'"
        )));
    };
    let clean_transport = current_transport
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(transport) = clean_transport {
        if transport != "chrome_extension" {
            return Err(BrowserApiError::conflict_already_claimed(format!(
                "delegated task '{task_id}' is already claimed by transport '{transport}'"
            )));
        }
    }

    let existing_owner = active_browser_claim_owner(workspace_root, task_id);
    let mut is_handoff = false;
    if current_status != "queued" {
        if let Some(ref owner) = existing_owner {
            let same_owner = claimant_id.as_deref() == Some(owner.as_str());
            let handoff_matches = handoff_from_claimant_id.as_deref() == Some(owner.as_str());
            if handoff_matches {
                is_handoff = true;
            } else if !same_owner {
                return Err(BrowserApiError::conflict_already_claimed(format!(
                    "delegated task '{task_id}' is already claimed by active claimant '{owner}'"
                )));
            }
        } else if clean_transport == Some("chrome_extension") {
            return Err(BrowserApiError::conflict_already_claimed(format!(
                "delegated task '{task_id}' is already running under chrome_extension"
            )));
        }
    }

    // Hard-locked Platform ToS Ceiling: max_concurrent = 1 active chrome_extension task.
    // Enforce running_ext_count == 0 for all OTHER tasks atomically inside the Immediate tx.
    let now_claim_s = crate::neural::now();
    let running_ext_count: usize = if has_exec_cols {
        tx.query_row(
            "SELECT COUNT(*) FROM delegated_tasks
             WHERE task_id != ?1
               AND status IN ('running', 'waiting_consultation')
               AND TRIM(COALESCE(execution_transport, '')) = 'chrome_extension'
               AND (lease_expires_at = 0 OR lease_expires_at >= ?2)",
            rusqlite::params![task_id, now_claim_s],
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?
        .max(0) as usize
    } else {
        0
    };
    if running_ext_count > 0 || running_ext_count >= browser_max_concurrency() {
        return Err(BrowserApiError::conflict(format!(
            "cannot claim delegated task '{task_id}': another chrome_extension task is already running (max_concurrency={})",
            browser_max_concurrency()
        )));
    }

    let view = workcell::claim_task_with_auth(&tx, Some(task_id), &lease, false)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    let requested_surface = view.surface.trim().to_owned();
    let effective_browser_surface = current_exec_surface
        .as_deref()
        .and_then(web_handoff::SurfaceTarget::from_surface_str)
        .or_else(|| web_handoff::SurfaceTarget::from_surface_str(&view.surface))
        .map(|target| target.surface_key().to_owned())
        .unwrap_or_else(|| "gemini_web_tasks".to_owned());

    if has_exec_cols {
        let claimed_rows = tx
            .execute(
                "UPDATE delegated_tasks
                 SET execution_surface = ?2,
                     execution_transport = 'chrome_extension',
                     updated = ?3
                 WHERE task_id = ?1
                   AND status IN ('queued', 'running', 'waiting_consultation')
                   AND (execution_transport IS NULL OR TRIM(execution_transport) = '' OR TRIM(execution_transport) = 'chrome_extension')",
                rusqlite::params![task_id, &effective_browser_surface, crate::neural::now()],
            )
            .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
        if claimed_rows == 0 {
            return Err(BrowserApiError::conflict_already_claimed(format!(
                "delegated task '{task_id}' is already claimed by another transport"
            )));
        }
    }
    if let Some(m_id) = model_id.as_deref().or(model_name.as_deref()) {
        workcell::update_task_effective_model(&tx, task_id, m_id, model_name.as_deref());
    }

    tx.commit()
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    if let Some(ref cid) = claimant_id {
        if current_status == "queued" || existing_owner.is_none() || is_handoff {
            set_active_browser_claim(workspace_root, task_id, cid);
        }
    } else if current_status == "queued" {
        clear_active_browser_claim(workspace_root, task_id);
    }
    drop(_claim_guard);

    touch_browser_bridge_activity_with_plan(
        workspace_root,
        detected_model.as_deref(),
        detected_plan,
    );

    let prev = crate::neural::live::read_workcell(workspace_root, task_id);
    let prev_bytes = prev.as_ref().map_or(0, |p| p.stream_bytes);
    let prev_reasoning = prev.as_ref().and_then(|p| p.live_reasoning.clone());
    let prev_model = prev.as_ref().and_then(|p| p.workcell_model.clone());
    let prev_model_name = prev.as_ref().and_then(|p| p.workcell_model_name.clone());

    let claimed = serde_json::to_value(view)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    let actor = claimed
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("persona")
        .to_owned();
    let brief = claimed
        .get("brief")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let expected_output = claimed
        .get("expected_output")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let workspace_files: Vec<String> = claimed
        .get("workspace_files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let manifest_mode = std::fs::read(
        workspace_root
            .join(".agents")
            .join("workcells")
            .join(format!("{task_id}.json")),
    )
    .ok()
    .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
    .and_then(|v| v.get("mode").and_then(Value::as_str).map(ToOwned::to_owned));

    let mode = mode_for_browser_surface(
        &effective_browser_surface,
        payload
            .get("mode")
            .or_else(|| payload.get("surface_mode"))
            .and_then(Value::as_str)
            .or(manifest_mode.as_deref()),
    );

    let claim_banner = format!(
        "ACP · Gemini Browser ({mode}) claimed · launching session…"
    );
    let merged_reasoning = match prev_reasoning.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(prev_r) if prev_r.contains(&claim_banner) => prev_r.to_owned(),
        Some(prev_r) => {
            let mut combined = format!("{prev_r}\n{claim_banner}");
            let len = combined.chars().count();
            if len > 1800 {
                combined = combined.chars().skip(len - 1800).collect();
            }
            combined
        }
        None => claim_banner.clone(),
    };
    let eff_model = model_id.clone().or_else(|| model_name.clone()).or(prev_model);
    let eff_model_name = model_name.clone().or(prev_model_name);

    // Put the claim banner in `live_reasoning` (NOT `live_preview`) so it never blocks
    // Studio's ThinkingSelf animation or gets concatenated onto the first streamed text delta.
    crate::neural::live::write_workcell_progress_with_model(
        workspace_root,
        task_id,
        &effective_browser_surface,
        prev_bytes.max(claim_banner.len() as u64),
        None,
        Some(merged_reasoning),
        Some(crate::neural::live::LivePreviewKind::Thinking),
        eff_model.clone(),
        eff_model_name.clone(),
    );
    crate::neural::live::write_workcell_execution_meta(
        workspace_root,
        task_id,
        &effective_browser_surface,
        Some(effective_browser_surface.clone()),
        Some("chrome_extension".to_owned()),
        None,
    );
    crate::neural::live::notify_studio_wakeup(workspace_root);

    record_browser_acp_event(
        workspace_root,
        task_id,
        "session_claimed",
        Some(claim_banner),
        eff_model,
        eff_model_name,
        Some("personas_claim_delegated_task".to_owned()),
        Some("running".to_owned()),
        None,
    );

    let bootstrap_prompt = web_handoff::format_browser_acp_bootstrap_prompt(
        task_id,
        &actor,
        &effective_browser_surface,
        &mode,
        model_name.as_deref().or(model_id.as_deref()),
        &workspace_files,
        &brief,
        expected_output.as_deref(),
    );

    let response_requested_surface = if requested_surface.is_empty() {
        effective_browser_surface.clone()
    } else {
        requested_surface
    };

    Ok(json!({
        "ok": true,
        "task_id": task_id,
        "surface": effective_browser_surface,
        "requested_surface": response_requested_surface,
        "execution_surface": effective_browser_surface,
        "execution_transport": "chrome_extension",
        "mode": mode,
        "actor": actor,
        "mcp_url": format!("http://127.0.0.1:{port}/mcp"),
        "claimed": claimed,
        "acp_bootstrap_prompt": bootstrap_prompt,
    }))
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().rev().nth(max_chars) {
        Some((byte_idx, ch)) => s[byte_idx + ch.len_utf8()..].to_owned(),
        None => s.to_owned(),
    }
}

fn handle_browser_complete(
    workspace_root: &Path,
    payload: &Value,
) -> Result<Value, BrowserApiError> {
    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BrowserApiError::bad_request("missing task_id"))?;
    let summary = payload
        .get("summary")
        .and_then(Value::as_str)
        .ok_or_else(|| BrowserApiError::bad_request("missing summary"))?;
    let artifacts: Vec<Value> = payload
        .get("artifacts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let claimant_id = payload
        .get("claimant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let handoff_from_claimant_id = payload
        .get("handoff_from_claimant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let lease = resolve_companion_lease_token(workspace_root, task_id, payload)
        .map_err(BrowserApiError::bad_request)?;

    let _claim_guard = BROWSER_CLAIM_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let mut store = Store::open_lightweight(workspace_root)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
    let tx = store
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    let has_exec_cols = Store::delegated_tasks_has_execution_columns(&tx);
    let existing: Option<(String, Option<String>, String)> = if has_exec_cols {
        rusqlite::OptionalExtension::optional(tx.query_row(
            "SELECT status, execution_transport, lease_token_hash FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ))
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?
    } else {
        rusqlite::OptionalExtension::optional(tx.query_row(
            "SELECT status, NULL, lease_token_hash FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ))
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?
    };
    let Some((status, current_transport, stored_hash)) = existing else {
        return Err(BrowserApiError::bad_request(format!(
            "unknown delegated task '{task_id}'"
        )));
    };
    if !ct_eq_str(&workcell::hash_lease_token(&lease), &stored_hash) {
        return Err(BrowserApiError::bad_request("invalid lease token"));
    }
    if matches!(
        status.as_str(),
        "completed" | "failed" | "cancelled" | "uncertain"
    ) {
        return Err(BrowserApiError::conflict(format!(
            "cannot complete task '{task_id}' in terminal state '{status}'"
        )));
    }
    if let Some(tr) = current_transport
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if tr != "chrome_extension" {
            return Err(BrowserApiError::conflict(format!(
                "cannot complete task '{task_id}': owned by transport '{tr}', not 'chrome_extension'"
            )));
        }
    }
    if claimant_id.is_some() || handoff_from_claimant_id.is_some() {
        if let Some(owner) = active_browser_claim_owner(workspace_root, task_id) {
            let owner_matches = claimant_id.as_deref() == Some(owner.as_str())
                || handoff_from_claimant_id.as_deref() == Some(owner.as_str());
            if !owner_matches {
                let presented = claimant_id.as_deref().unwrap_or("<none>");
                return Err(BrowserApiError::conflict(format!(
                    "cannot complete task '{task_id}': owned by active claimant '{owner}', not '{presented}'"
                )));
            }
        }
    }

    let receipt = workcell::complete_task_via_mcp_with_auth(
        &tx,
        task_id,
        &lease,
        false,
        summary,
        &artifacts,
    )
    .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
    tx.commit()
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
    drop(_claim_guard);

    workcell::signal_workcell_completed(&receipt.task_id);
    clear_browser_task_runtime_state(workspace_root, &receipt.task_id);
    {
        let _stream_guard = BROWSER_STREAM_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::neural::live::remove_workcell(workspace_root, &receipt.task_id);
    }
    crate::neural::runner::notify_workspace_wakeup(workspace_root);
    let receipt_val =
        serde_json::to_value(&receipt).map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
    record_browser_acp_event(
        workspace_root,
        task_id,
        "task_completed",
        Some(summary.to_owned()),
        None,
        None,
        Some("personas_complete_task".to_owned()),
        Some("completed".to_owned()),
        Some(receipt_val.clone()),
    );
    Ok(receipt_val)
}

fn handle_browser_stream(workspace_root: &Path, payload: &Value) -> Result<Value, String> {
    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing task_id".to_owned())?;
    let claimant_id = payload
        .get("claimant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let handoff_from_claimant_id = payload
        .get("handoff_from_claimant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let lease = resolve_companion_lease_token(workspace_root, task_id, payload)?;

    let model_id = payload
        .get("model_id")
        .or_else(|| payload.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let model_name = payload
        .get("model_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let detected_model = {
        let dm = payload
            .get("detected_model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (dm, model_name.as_deref()) {
            (Some(d), Some(m)) => {
                if is_generic_browser_model(d) && !is_generic_browser_model(m) {
                    Some(m.to_owned())
                } else {
                    Some(d.to_owned())
                }
            }
            (Some(d), None) => Some(d.to_owned()),
            (None, Some(m)) => Some(m.to_owned()),
            (None, None) => None,
        }
    };
    let detected_plan = payload
        .get("detected_plan")
        .and_then(Value::as_str)
        .and_then(normalize_detected_browser_plan);

    let store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let has_exec_cols = Store::delegated_tasks_has_execution_columns(&store.db);
    struct StreamTaskMeta {
        surface: String,
        exec_surface: Option<String>,
        exec_transport: Option<String>,
        status: String,
        stored_hash: String,
    }
    let row: Option<StreamTaskMeta> = if has_exec_cols {
        rusqlite::OptionalExtension::optional(store.db.query_row(
            "SELECT surface, execution_surface, execution_transport, status, lease_token_hash FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| {
                Ok(StreamTaskMeta {
                    surface: r.get(0)?,
                    exec_surface: r.get(1)?,
                    exec_transport: r.get(2)?,
                    status: r.get(3)?,
                    stored_hash: r.get(4)?,
                })
            },
        ))
        .map_err(|e| e.to_string())?
    } else {
        rusqlite::OptionalExtension::optional(store.db.query_row(
            "SELECT surface, NULL, NULL, status, lease_token_hash FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| {
                Ok(StreamTaskMeta {
                    surface: r.get(0)?,
                    exec_surface: r.get(1)?,
                    exec_transport: r.get(2)?,
                    status: r.get(3)?,
                    stored_hash: r.get(4)?,
                })
            },
        ))
        .map_err(|e| e.to_string())?
    };
    let Some(StreamTaskMeta {
        surface,
        exec_surface,
        exec_transport,
        status,
        stored_hash,
    }) = row
    else {
        return Err(format!("unknown delegated task '{task_id}'"));
    };
    let effective_surface = exec_surface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(surface.as_str());
    if matches!(
        status.as_str(),
        "completed" | "cancelled" | "failed" | "uncertain"
    ) {
        if !ct_eq_str(&workcell::hash_lease_token(&lease), &stored_hash) {
            return Err("invalid lease token".to_owned());
        }
        clear_browser_task_runtime_state(workspace_root, task_id);
        touch_browser_bridge_activity_with_plan(
            workspace_root,
            detected_model.as_deref(),
            detected_plan,
        );
        return Ok(json!({
            "ok": true,
            "ignored": true,
            "abort": true,
            "cancelled": status == "cancelled",
            "task_status": status,
        }));
    }

    workcell::verify_active_task_lease(&store.db, task_id, &lease).map_err(|e| e.to_string())?;
    if let Some(tr) = exec_transport
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if tr != "chrome_extension" {
            return Err(format!(
                "cannot stream task '{task_id}': owned by transport '{tr}', not 'chrome_extension'"
            ));
        }
    }
    if claimant_id.is_some() || handoff_from_claimant_id.is_some() {
        if let Some(owner) = active_browser_claim_owner(workspace_root, task_id) {
            let owner_matches = claimant_id.as_deref() == Some(owner.as_str())
                || handoff_from_claimant_id.as_deref() == Some(owner.as_str());
            if !owner_matches {
                let presented = claimant_id.as_deref().unwrap_or("<none>");
                return Err(format!(
                    "cannot stream task '{task_id}': owned by active claimant '{owner}', not '{presented}'"
                ));
            }
        }
    }
    workcell::renew_active_task_lease(&store.db, task_id, 600, 7200);
    touch_browser_bridge_activity_with_plan(
        workspace_root,
        detected_model.as_deref(),
        detected_plan,
    );

    let delta = payload
        .get("delta")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_thought = payload
        .get("is_thought")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("");

    let (stream_bytes, preview, reasoning, eff_model, eff_model_name) = {
        let _stream_guard = BROWSER_STREAM_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // Re-verify non-terminal status & transport inside BROWSER_STREAM_LOCK so a racing
        // /complete or /fail can never have its deleted `.stream-wc-*` file resurrected.
        let latest_state: Option<(String, Option<String>)> = if has_exec_cols {
            rusqlite::OptionalExtension::optional(store.db.query_row(
                "SELECT status, execution_transport FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ))
            .ok()
            .flatten()
        } else {
            rusqlite::OptionalExtension::optional(store.db.query_row(
                "SELECT status, NULL FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ))
            .ok()
            .flatten()
        };
        if let Some((cur_status, cur_tr)) = latest_state {
            if matches!(
                cur_status.as_str(),
                "completed" | "cancelled" | "failed" | "uncertain"
            ) {
                return Ok(json!({
                    "ok": true,
                    "ignored": true,
                    "abort": true,
                    "cancelled": cur_status == "cancelled",
                    "task_status": cur_status,
                }));
            }
            if let Some(tr) = cur_tr.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if tr != "chrome_extension" {
                    return Err(format!(
                        "cannot stream task '{task_id}': owned by transport '{tr}', not 'chrome_extension'"
                    ));
                }
            }
        }

        let prev = crate::neural::live::read_workcell(workspace_root, task_id);
        let prev_bytes = prev.as_ref().map_or(0, |p| p.stream_bytes);
        let prev_preview = prev.as_ref().and_then(|p| p.live_preview.clone());
        let prev_reasoning = prev.as_ref().and_then(|p| p.live_reasoning.clone());
        let prev_model = prev.as_ref().and_then(|p| p.workcell_model.clone());
        let prev_model_name = prev.as_ref().and_then(|p| p.workcell_model_name.clone());

        let preview = payload
            .get("preview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| tail_chars(s, 1800))
            .or_else(|| {
                if !is_thought && !delta.is_empty() {
                    let mut combined = prev_preview.unwrap_or_default();
                    combined.push_str(delta);
                    Some(tail_chars(&combined, 1800))
                } else {
                    prev_preview
                }
            });
        let reasoning = payload
            .get("reasoning")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| tail_chars(s, 1800))
            .or_else(|| {
                if is_thought && !delta.is_empty() {
                    let mut combined = prev_reasoning.unwrap_or_default();
                    combined.push_str(delta);
                    Some(tail_chars(&combined, 1800))
                } else {
                    prev_reasoning
                }
            });

        let stream_bytes = payload
            .get("stream_bytes")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| prev_bytes.saturating_add(delta.len() as u64))
            .max(prev_bytes)
            .max(1);

        let kind = if is_thought || phase.eq_ignore_ascii_case("thinking") {
            Some(crate::neural::live::LivePreviewKind::Thinking)
        } else if preview.is_some() {
            Some(crate::neural::live::LivePreviewKind::Decision)
        } else {
            Some(crate::neural::live::LivePreviewKind::Thinking)
        };

        let eff_model = model_id.clone().or_else(|| prev_model.clone());
        let eff_model_name = model_name.clone().or_else(|| prev_model_name.clone());
        let model_changed = (eff_model != prev_model) || (eff_model_name != prev_model_name);
        if model_changed {
            if let Some(m_id) = eff_model.as_deref().or(eff_model_name.as_deref()) {
                workcell::update_task_effective_model(
                    &store.db,
                    task_id,
                    m_id,
                    eff_model_name.as_deref(),
                );
            }
        }

        crate::neural::live::write_workcell_progress_with_model(
            workspace_root,
            task_id,
            effective_surface,
            stream_bytes,
            preview.clone(),
            reasoning.clone(),
            kind,
            eff_model.clone(),
            eff_model_name.clone(),
        );
        (stream_bytes, preview, reasoning, eff_model, eff_model_name)
    };

    let session_update = payload
        .get("session_update")
        .and_then(Value::as_str)
        .unwrap_or(if is_thought {
            "agent_thought_chunk"
        } else {
            "agent_message_chunk"
        });
    let event_text = if !delta.is_empty() {
        Some(delta.to_owned())
    } else if is_thought {
        reasoning
    } else {
        preview
    };
    let seq = record_browser_acp_event(
        workspace_root,
        task_id,
        session_update,
        event_text,
        eff_model,
        eff_model_name,
        None,
        Some(if phase.is_empty() { "streaming".to_owned() } else { phase.to_owned() }),
        None,
    );

    Ok(json!({
        "ok": true,
        "task_id": task_id,
        "seq": seq,
        "stream_bytes": stream_bytes,
    }))
}

fn handle_browser_fail(
    workspace_root: &Path,
    port_opt: Option<u16>,
    payload: &Value,
) -> Result<Value, BrowserApiError> {
    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BrowserApiError::bad_request("missing task_id"))?;
    let claimant_id = payload
        .get("claimant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let handoff_from_claimant_id = payload
        .get("handoff_from_claimant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let no_failover = payload
        .get("no_failover")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error_summary = payload
        .get("error")
        .or_else(|| payload.get("reason"))
        .or_else(|| payload.get("summary"))
        .or_else(|| payload.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Browser workcell execution failed");
    let partial_output = payload
        .get("partial_output")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let lease = resolve_companion_lease_token(workspace_root, task_id, payload)
        .map_err(BrowserApiError::bad_request)?;

    let _claim_guard = BROWSER_CLAIM_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let mut store = Store::open_lightweight(workspace_root)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    let tx = store
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    workcell::verify_active_task_lease(&tx, task_id, &lease)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

    let has_exec_cols = Store::delegated_tasks_has_execution_columns(&tx);
    let (current_exec_surface, current_transport): (Option<String>, Option<String>) =
        if has_exec_cols {
            rusqlite::OptionalExtension::optional(tx.query_row(
                "SELECT execution_surface, execution_transport FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![task_id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
            ))
            .map_err(|e| BrowserApiError::bad_request(e.to_string()))?
            .unwrap_or((None, None))
        } else {
            (None, None)
        };
    let clean_transport = current_transport
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(transport) = clean_transport {
        if transport != "chrome_extension" {
            return Err(BrowserApiError::conflict(format!(
                "cannot fail task '{task_id}': owned by transport '{transport}', not 'chrome_extension'"
            )));
        }
    }

    if let Some(owner) = active_browser_claim_owner(workspace_root, task_id) {
        let owner_matches = claimant_id.as_deref() == Some(owner.as_str())
            || handoff_from_claimant_id.as_deref() == Some(owner.as_str());
        if !owner_matches {
            let presented = claimant_id.as_deref().unwrap_or("<none>");
            return Err(BrowserApiError::conflict(format!(
                "cannot fail task '{task_id}': owned by active claimant '{owner}', not '{presented}'"
            )));
        }
    }

    let (work, actor, surface, brief_digest): (String, String, String, String) = tx
        .query_row(
            "SELECT work, actor, surface, brief_digest FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
    let effective_surface = current_exec_surface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| surface.clone());

    // Trip the persistent circuit breaker FIRST on safety/abuse signals so subsequent dispatches
    // and failover surface selection observe the open breaker immediately.
    let trigger_cb = payload
        .get("unusual_traffic")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || is_browser_unusual_traffic_error(error_summary);
    let cb_until = if trigger_cb {
        let default_cb = if is_severe_browser_safety_error(error_summary) {
            SEVERE_BROWSER_CIRCUIT_BREAKER_SECS
        } else {
            default_browser_circuit_breaker_secs()
        };
        let cb_secs = payload
            .get("cooldown_secs")
            .and_then(Value::as_u64)
            .unwrap_or(default_cb)
            .clamp(
                crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS,
                SEVERE_BROWSER_CIRCUIT_BREAKER_SECS,
            );
        let until = trigger_browser_circuit_breaker(workspace_root, cb_secs, error_summary);
        record_browser_acp_event(
            workspace_root,
            task_id,
            "circuit_breaker_triggered",
            Some(error_summary.to_owned()),
            None,
            None,
            None,
            Some("cooldown".to_owned()),
            Some(json!({
                "circuit_breaker_until_unix": until,
                "reason": error_summary,
            })),
        );
        Some(until)
    } else {
        None
    };

    let failover_mcp_url = port_opt
        .map(|p| format!("http://127.0.0.1:{p}/mcp"))
        .or_else(|| active_workspace_mcp_url(workspace_root))
        .or_else(|| discover_live_workspace_gateway(workspace_root).map(|ep| ep.mcp_url));
    let is_browser_failover_eligible = workcell::is_gemini_browser_surface(&effective_surface)
        || clean_transport == Some("chrome_extension");
    let fallback_desc = if !no_failover && is_browser_failover_eligible && failover_mcp_url.is_some()
    {
        let mut exclude: Vec<&str> = Vec::with_capacity(2);
        if !surface.trim().is_empty() {
            exclude.push(surface.as_str());
        }
        if !effective_surface.trim().is_empty()
            && !effective_surface.eq_ignore_ascii_case(&surface)
        {
            exclude.push(effective_surface.as_str());
        }
        workcell::select_fallback_acp_surface(&exclude, crate::fabric::now_unix_secs())
    } else {
        None
    };

    if let (Some(desc), Some(mcp_url)) = (fallback_desc, failover_mcp_url) {
        let ts = crate::neural::now();
        let cause = workcell::summarize_failover_cause(error_summary);
        let failover_reason = format!(
            "Browser extension failed ({cause}); failed over to {}",
            desc.id
        );
        let changed = if has_exec_cols {
            tx.execute(
                "UPDATE delegated_tasks
                 SET status = 'running',
                     execution_surface = ?2,
                     execution_transport = 'cli_acp_failover',
                     failover_reason = ?3,
                     revision = revision + 1,
                     updated = ?4
                 WHERE task_id = ?1
                   AND status IN ('queued', 'running', 'waiting_consultation')
                   AND (execution_transport IS NULL OR TRIM(execution_transport) IN ('', 'chrome_extension'))",
                rusqlite::params![task_id, &desc.id, &failover_reason, ts],
            )
            .map_err(|e| BrowserApiError::bad_request(e.to_string()))?
        } else {
            tx.execute(
                "UPDATE delegated_tasks
                 SET status = 'running', revision = revision + 1, updated = ?2
                 WHERE task_id = ?1
                   AND status IN ('queued', 'running', 'waiting_consultation')",
                rusqlite::params![task_id, ts],
            )
            .map_err(|e| BrowserApiError::bad_request(e.to_string()))?
        };
        if changed == 0 {
            return Err(BrowserApiError::conflict(format!(
                "cannot fail over task '{task_id}': already transitioned or claimed by another transport"
            )));
        }
        {
            let expired_consultations = tx
                .execute(
                    "UPDATE delegated_consultations SET status='expired' WHERE task_id=?1 AND status='pending'",
                    rusqlite::params![task_id],
                )
                .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;

            let failover_payload = json!({
                "task_id": task_id,
                "milestone": failover_reason,
                "requested_surface": surface,
                "execution_surface": desc.id,
                "execution_transport": "cli_acp_failover",
                "failover_reason": failover_reason,
                "reported_at": ts,
            });
            if let Ok(payload_bytes) = serde_json::to_vec(&failover_payload) {
                if let Ok(digest) =
                    crate::neural::store::put_bytes(&tx, "application/json", &payload_bytes)
                {
                    let _ = tx.execute(
                        "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                         VALUES(?1, ?2, ?3, ?4, ?5, NULL, ?6)",
                        rusqlite::params![
                            &work,
                            format!("workcell:{task_id}"),
                            &actor,
                            workcell::TASK_PROGRESS_EVENT_KIND,
                            digest,
                            ts,
                        ],
                    );
                }
            }

            let brief_val: Value = rusqlite::OptionalExtension::optional(tx.query_row(
                "SELECT bytes FROM objects WHERE digest = ?1",
                rusqlite::params![&brief_digest],
                |r| r.get::<_, Vec<u8>>(0),
            ))
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| json!({}));
            let brief = brief_val
                .get("brief")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let expected_output = brief_val
                .get("expected_output")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let manifest_mode = std::fs::read(
                workspace_root
                    .join(".agents")
                    .join("workcells")
                    .join(format!("{task_id}.json")),
            )
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .and_then(|v| v.get("mode").and_then(Value::as_str).map(ToOwned::to_owned));
            let mode = mode_for_browser_surface(&effective_surface, manifest_mode.as_deref());
            let working_directory = workcell::resolve_authorized_task_workdir(
                &tx,
                Some(task_id),
                &lease,
                false,
            )
            .unwrap_or_else(|_| workspace_root.to_path_buf());

            tx.commit()
                .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
            drop(_claim_guard);

            clear_browser_task_runtime_state(workspace_root, task_id);
            record_browser_task_activity(workspace_root);
            if let Ok(reg) = crate::fabric::FabricRegistry::open_default() {
                let _ = reg.record_browser_pacing(
                    workcell::browser_inter_task_cooldown_with_jitter_secs_in(Some(&reg)),
                    crate::fabric::now_unix_secs(),
                );
            }
            if expired_consultations > 0 {
                notify_workspace_consultation(workspace_root);
            }

            let exec_surface_id = desc.id.clone();
            let spec = workcell::BrowserFailoverSpec {
                workspace_root: workspace_root.to_path_buf(),
                working_directory,
                task_id: task_id.to_owned(),
                work,
                actor,
                requested_surface: surface,
                mode,
                brief,
                expected_output,
                lease_token: lease.clone(),
                mcp_url,
                fallback_desc: desc,
                reason: failover_reason.clone(),
                already_claimed_in_db: true,
            };

            if let Err(spawn_err) = workcell::spawn_browser_cli_acp_failover(spec) {
                let combined_err =
                    format!("{error_summary} (CLI ACP failover spawn failed: {spawn_err})");
                let _ = Store::open_lightweight(workspace_root).and_then(|mut st| {
                    st.transaction(|tx2| {
                        workcell::fail_task_via_mcp_with_auth(
                            tx2,
                            task_id,
                            &lease,
                            false,
                            &combined_err,
                        )
                    })
                });
                crate::neural::live::remove_workcell(workspace_root, task_id);
                crate::neural::runner::notify_workspace_wakeup(workspace_root);
                crate::neural::live::notify_studio_wakeup(workspace_root);
                return Err(BrowserApiError::bad_request(combined_err));
            }

            record_browser_acp_event(
                workspace_root,
                task_id,
                "task_failover",
                Some(failover_reason.clone()),
                None,
                None,
                None,
                Some("failover_running".to_owned()),
                Some(json!({
                    "execution_surface": exec_surface_id,
                    "execution_transport": "cli_acp_failover",
                    "failover_reason": failover_reason,
                })),
            );
            touch_browser_bridge_activity(workspace_root, None);
            crate::neural::runner::notify_workspace_wakeup(workspace_root);
            crate::neural::live::notify_studio_wakeup(workspace_root);

            let mut resp = json!({
                "ok": true,
                "task_id": task_id,
                "status": "failover_running",
                "failed_over": true,
                "execution_surface": exec_surface_id,
                "execution_transport": "cli_acp_failover",
                "failover_reason": failover_reason,
            });
            if let Some(until) = cb_until {
                if let Some(obj) = resp.as_object_mut() {
                    obj.insert("circuit_breaker_until_unix".to_owned(), json!(until));
                }
            }
            return Ok(resp);
        }
    }

    let receipt = workcell::fail_task_with_partial_via_mcp_with_auth(
        &tx,
        task_id,
        &lease,
        false,
        error_summary,
        partial_output.as_deref(),
    )
    .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
    tx.commit()
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
    drop(_claim_guard);

    clear_browser_task_runtime_state(workspace_root, &receipt.task_id);
    {
        let _stream_guard = BROWSER_STREAM_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::neural::live::remove_workcell(workspace_root, &receipt.task_id);
    }
    let receipt_val = serde_json::to_value(&receipt)
        .map_err(|e| BrowserApiError::bad_request(e.to_string()))?;
    record_browser_acp_event(
        workspace_root,
        &receipt.task_id,
        "task_failed",
        Some(error_summary.to_owned()),
        None,
        None,
        None,
        Some("failed".to_owned()),
        Some(receipt_val.clone()),
    );

    touch_browser_bridge_activity(workspace_root, None);
    crate::neural::runner::notify_workspace_wakeup(workspace_root);
    crate::neural::live::notify_studio_wakeup(workspace_root);

    let mut resp = json!({
        "ok": true,
        "task_id": receipt.task_id,
        "status": receipt.status,
        "failed_over": false,
        "receipt": receipt_val,
    });
    if let Some(until) = cb_until {
        if let Some(obj) = resp.as_object_mut() {
            obj.insert("circuit_breaker_until_unix".to_owned(), json!(until));
        }
    }
    Ok(resp)
}

async fn handle_browser_acp_tool(
    workspace_root: &Path,
    payload: &Value,
    consult_rx: &mut watch::Receiver<u64>,
) -> Result<Value, String> {
    let task_id = payload
        .get("task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing task_id".to_owned())?;
    let tool = payload
        .get("tool")
        .or_else(|| payload.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing tool name".to_owned())?;
    let mut args = payload
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = args.as_object_mut() {
        obj.entry("task_id".to_owned())
            .or_insert_with(|| Value::String(task_id.to_owned()));
    }

    let lease = resolve_companion_lease_token(workspace_root, task_id, payload)?;

    if let Ok(store) = Store::open_lightweight(workspace_root) {
        if let Ok(Some((status, stored_hash))) = rusqlite::OptionalExtension::optional(
            store.db.query_row(
                "SELECT status, lease_token_hash FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![task_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            ),
        ) {
            if matches!(
                status.as_str(),
                "cancelled" | "failed" | "completed" | "uncertain"
            ) {
                if !ct_eq_str(&workcell::hash_lease_token(&lease), &stored_hash) {
                    return Err("invalid lease token".to_owned());
                }
                clear_browser_task_runtime_state(workspace_root, task_id);
                touch_browser_bridge_activity(workspace_root, None);
                return Ok(json!({
                    "ok": false,
                    "abort": true,
                    "cancelled": status == "cancelled",
                    "task_id": task_id,
                    "task_status": status,
                    "tool": tool,
                    "error": format!("task '{task_id}' is already in terminal state '{status}'"),
                }));
            }
            if ct_eq_str(&workcell::hash_lease_token(&lease), &stored_hash) {
                workcell::renew_active_task_lease(&store.db, task_id, 600, 7200);
            }
        }
    }

    touch_browser_bridge_activity(workspace_root, None);

    record_browser_acp_event(
        workspace_root,
        task_id,
        "tool_call",
        Some(format!("ACP tool call: {tool}")),
        None,
        None,
        Some(tool.to_owned()),
        Some("in_progress".to_owned()),
        Some(args.clone()),
    );

    let tool_res = match tool {
        "personas_claim_delegated_task" | "personas_claim_task" => {
            handle_claim_tool(workspace_root, &lease, false, &args)
        }
        "personas_consult_persona" => {
            handle_consult_tool(workspace_root, &lease, false, &args, consult_rx).await
        }
        "personas_poll_consultation" => {
            handle_poll_tool(workspace_root, &lease, false, &args)
        }
        "personas_report_progress" => {
            handle_report_progress_tool(workspace_root, &lease, false, &args)
        }
        "personas_complete_task" => {
            handle_complete_task_tool(workspace_root, &lease, false, &args)
        }
        "personas_workspace_list" => {
            handle_workspace_list_tool(workspace_root, &lease, false, &args)
        }
        "personas_workspace_search" => {
            handle_workspace_search_tool(workspace_root, &lease, false, &args)
        }
        "personas_workspace_read" => {
            handle_workspace_read_tool(workspace_root, &lease, false, &args)
        }
        other => Err(format!(
            "tool '{other}' is not allowlisted for Browser-ACP execution"
        )),
    };

    match tool_res {
        Ok(result) => {
            let status_label = if tool == "personas_complete_task" {
                "completed"
            } else {
                "ok"
            };
            record_browser_acp_event(
                workspace_root,
                task_id,
                if tool == "personas_complete_task" {
                    "task_completed"
                } else {
                    "tool_call_update"
                },
                Some(format!("ACP tool {tool} succeeded")),
                None,
                None,
                Some(tool.to_owned()),
                Some(status_label.to_owned()),
                Some(result.clone()),
            );
            Ok(json!({
                "ok": true,
                "task_id": task_id,
                "tool": tool,
                "result": result,
            }))
        }
        Err(err) => {
            record_browser_acp_event(
                workspace_root,
                task_id,
                "tool_call_update",
                Some(format!("ACP tool {tool} failed: {err}")),
                None,
                None,
                Some(tool.to_owned()),
                Some("failed".to_owned()),
                Some(json!({ "error": err })),
            );
            Ok(json!({
                "ok": false,
                "task_id": task_id,
                "tool": tool,
                "error": err,
            }))
        }
    }
}

fn handle_workcell_state(workspace_root: &Path) -> Result<Value, String> {
    let store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let mut snapshot =
        workcell::list_tasks_and_consultations(&store.db, None).map_err(|e| e.to_string())?;
    if let Some(tasks) = snapshot.get_mut("tasks").and_then(Value::as_array_mut) {
        for task in tasks {
            if let Some(tid) = task
                .get("task_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
            {
                let surface = task
                    .get("execution_surface")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        task.get("surface")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("gemini_web_tasks");
                let mode = mode_for_browser_surface(
                    surface,
                    task.get("mode").and_then(Value::as_str),
                );
                if let Some(obj) = task.as_object_mut() {
                    obj.insert(
                        "atomic_prompt".to_owned(),
                        Value::String(web_handoff::format_atomic_prompt_with_mode(
                            &tid, &mode, None,
                        )),
                    );
                }
            }
        }
    }
    if let Some(obj) = snapshot.as_object_mut() {
        obj.insert(
            "bridge".to_owned(),
            serde_json::to_value(browser_bridge_status(workspace_root)).unwrap_or(Value::Null),
        );
    }
    Ok(snapshot)
}

fn handle_workcell_envelope_submit(workspace_root: &Path, body: &[u8]) -> Result<Value, String> {
    let payload: Value = serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let lease_token = payload
        .get("lease_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing lease_token".to_owned())?;
    let raw_envelope = match payload.get("envelope_json") {
        Some(Value::String(s)) => s.trim().to_owned(),
        _ => match payload.get("envelope") {
            Some(v) => v.to_string(),
            None => return Err("missing envelope_json or envelope".to_owned()),
        },
    };
    let mut store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let receipt = web_handoff::ingest_inbound_envelope(&mut store, &raw_envelope, lease_token)
        .map_err(|e| e.to_string())?;
    workcell::signal_workcell_completed(&receipt.task_id);
    clear_browser_task_runtime_state(workspace_root, &receipt.task_id);
    {
        let _stream_guard = BROWSER_STREAM_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::neural::live::remove_workcell(workspace_root, &receipt.task_id);
    }
    crate::neural::runner::notify_workspace_wakeup(workspace_root);
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

fn resolve_companion_lease_token(
    workspace_root: &std::path::Path,
    task_id: &str,
    payload: &Value,
) -> Result<String, String> {
    if let Some(explicit) = payload
        .get("lease_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(explicit.to_owned());
    }
    let tid = task_id.trim();
    if tid.is_empty()
        || !tid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("missing or invalid task_id".to_owned());
    }
    let manifest_path = workspace_root
        .join(".agents")
        .join("workcells")
        .join(format!("{tid}.json"));
    let raw = std::fs::read(&manifest_path)
        .map_err(|_| format!("no local workcell manifest for '{tid}'; supply lease_token"))?;
    let val: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    val.get("lease_token")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| "workcell manifest missing lease_token".to_owned())
}

fn escape_html_attr(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render_workcell_companion_html(focus_task_id: Option<&str>, port: u16) -> String {
    let focus_escaped = escape_html_attr(focus_task_id.unwrap_or("all"));
    let focus_json = serde_json::to_string(focus_task_id.unwrap_or(""))
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>AI-Personas Gemini Task/Chat &amp; Workcell Bridge (127.0.0.1:{port})</title>
<style>
  body {{ font: 14px/1.45 system-ui, -apple-system, sans-serif; margin: 24px; background: #111318; color: #e8eaed; }}
  h1, h2 {{ margin: 0 0 10px; font-weight: 600; }}
  .grid {{ display: grid; grid-template-columns: 1fr 1fr; gap: 16px; margin-top: 16px; }}
  .card {{ background: #1b1f27; border: 1px solid #2c3340; border-radius: 10px; padding: 14px; }}
  .row {{ border-top: 1px solid #2c3340; padding: 10px 0; }}
  .row:first-of-type {{ border-top: 0; }}
  .badge {{ display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 12px; background: #2c3340; margin-left: 6px; }}
  code, textarea, input {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }}
  textarea, input {{ width: 100%; box-sizing: border-box; background: #0f1217; color: #e8eaed; border: 1px solid #394252; border-radius: 6px; padding: 8px; margin-top: 6px; }}
  button, a.btn {{ display: inline-block; background: #3b82f6; color: #fff; text-decoration: none; border: 0; border-radius: 6px; padding: 6px 12px; cursor: pointer; margin-top: 6px; margin-right: 6px; font-size: 12px; }}
  button.secondary {{ background: #334155; }}
  .muted {{ color: #9aa0a6; font-size: 12px; }}
</style>
</head>
<body>
<h1>AI-Personas &harr; Google Gemini Browser ACP Bridge</h1>
<div class="muted">Loopback Streamable-HTTP MCP: <code id="mcpUrl">http://127.0.0.1:{port}/mcp</code> &middot; Focus Task: <code>{focus_escaped}</code> &middot; Bridge: <span id="bridgeBadge" class="badge">checking...</span></div>
<div style="margin-top:8px">
  <a class="btn" href="https://gemini.google.com/app#ap_mode=task&amp;ap_surface=gemini_web_tasks&amp;ap_port={port}" target="_blank" rel="noopener">Launch Gemini Task (ACP)</a>
  <a class="btn secondary" href="https://gemini.google.com/app#ap_mode=chat&amp;ap_surface=gemini_web_chat&amp;ap_port={port}" target="_blank" rel="noopener">Launch Gemini Chat (ACP)</a>
  <a class="btn secondary" href="https://gemini.google.com/app#ap_mode=agent&amp;ap_surface=gemini_web_agent&amp;ap_port={port}" target="_blank" rel="noopener">Launch Gemini Agent (ACP)</a>
  <a class="btn secondary" href="https://gemini.google.com/app#ap_mode=notebook&amp;ap_surface=gemini_web_notebook&amp;ap_port={port}" target="_blank" rel="noopener">Launch Gemini Notebook (ACP)</a>
</div>
<div class="grid">
  <div class="card">
    <h2>Persona Needs &amp; Dispatched Gemini Tasks</h2>
    <div id="tasks" class="muted">Loading...</div>
  </div>
  <div class="card">
    <h2>Live Gemini &harr; Persona Consultation Thread</h2>
    <div id="consultations" class="muted">Loading...</div>
  </div>
</div>
<div class="grid">
  <div class="card">
    <h2>1. Consult Persona Live from Gemini Task/Chat</h2>
    <label class="muted">Task ID (<code>wc_*</code>)</label>
    <input id="cTaskId" placeholder="wc_..." />
    <label class="muted" style="display:block;margin-top:6px">Target Persona (optional — defaults to task owner)</label>
    <input id="cPersona" placeholder="maya" />
    <label class="muted" style="display:block;margin-top:6px">Gemini Question / Decision Needed</label>
    <textarea id="cQuestion" rows="3" placeholder="Ask the owning persona to clarify requirements, trade-offs, or architecture..."></textarea>
    <button id="consultBtn">Consult Persona Live</button>
    <pre id="consultStatus" class="muted" style="white-space:pre-wrap;margin-top:8px"></pre>
  </div>
  <div class="card">
    <h2>2. Deliver Gemini Plan / Research Readout to Personas</h2>
    <label class="muted">Task ID (<code>wc_*</code>)</label>
    <input id="dTaskId" placeholder="wc_..." />
    <label class="muted" style="display:block;margin-top:6px">Progress Milestone or Final Gemini Plan / Research Summary</label>
    <textarea id="dSummary" rows="3" placeholder="Paste Gemini Task plan, research findings, or readout for persona consumption..."></textarea>
    <button id="progressBtn" class="secondary">Report Progress</button>
    <button id="completeBtn">Complete Task &amp; Deliver to Persona</button>
    <pre id="deliverStatus" class="muted" style="white-space:pre-wrap;margin-top:8px"></pre>
  </div>
</div>
<script>
const FOCUS = {focus_json};
document.getElementById('mcpUrl').textContent = window.location.origin + '/mcp';
if (FOCUS) {{
  document.getElementById('cTaskId').value = FOCUS;
  document.getElementById('dTaskId').value = FOCUS;
}}
function esc(s) {{
  return String(s ?? '').replace(/[&<>"']/g, c => ({{'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}}[c]));
}}
async function refresh() {{
  try {{
    const res = await fetch('/workcell/api/state', {{ cache: 'no-store' }});
    const data = await res.json();
    const br = data.bridge || {{}};
    const badgeEl = document.getElementById('bridgeBadge');
    if (badgeEl) {{
      badgeEl.textContent = br.connected
        ? `Chrome ACP Connected${{br.detected_model ? ' · ' + br.detected_model : ''}} (${{br.active_gemini_tabs || 0}} tab)`
        : 'Extension idle — load extensions/gemini-acp-bridge in chrome://extensions';
      badgeEl.style.background = br.connected ? '#0f766e' : '#334155';
    }}
    const tasks = (data.tasks || []).filter(t => !FOCUS || t.task_id === FOCUS);
    const cons = (data.consultations || []).filter(c => !FOCUS || c.task_id === FOCUS);
    if (!document.getElementById('cTaskId').value && tasks.length) {{
      document.getElementById('cTaskId').value = tasks[0].task_id;
      document.getElementById('dTaskId').value = tasks[0].task_id;
    }}
    document.getElementById('tasks').innerHTML = tasks.length ? tasks.map(t => {{
      const prompt = t.atomic_prompt || `@AI-Personas Claim delegated task ${{t.task_id}} (${{t.mode || 'task'}}) and consult ${{t.actor}} via personas_consult_persona.`;
      const milestones = (t.progress_milestones || []).map(m => `<li>${{esc(m.milestone)}}</li>`).join('');
      return `<div class="row">
        <div><strong><code>${{esc(t.task_id)}}</code></strong><span class="badge">${{esc(t.status)}}</span><span class="badge">${{esc(t.surface)}}</span>${{t.mode ? `<span class="badge">${{esc(t.mode)}}</span>` : ''}}${{t.model ? `<span class="badge">${{esc(t.model)}}</span>` : ''}}</div>
        <div class="muted">persona: ${{esc(t.actor)}} &middot; work: ${{esc(t.work)}} &middot; brief_ref: <code>${{esc(t.brief_reference || '')}}</code></div>
        <div style="margin-top:4px">${{esc(t.brief || '')}}</div>
        ${{milestones ? `<ul class="muted" style="margin:6px 0 0 18px">${{milestones}}</ul>` : ''}}
        ${{t.result_summary ? `<div style="margin-top:6px;color:#93c5fd"><strong>Delivered Readout (<code>${{esc(t.result_reference || '')}}</code>):</strong> ${{esc(t.result_summary)}}</div>` : ''}}
        <button data-prompt="${{esc(prompt + '\n\nBrief:\n' + (t.brief || ''))}}" onclick="navigator.clipboard.writeText(this.dataset.prompt)">Copy Prompt + Brief for Gemini</button>
      </div>`;
    }}).join('') : 'No delegated tasks yet.';
    document.getElementById('consultations').innerHTML = cons.length ? cons.map(c => `<div class="row">
      <div><strong><code>${{esc(c.consultation_id)}}</code></strong><span class="badge">${{esc(c.effective_status || c.status)}}</span></div>
      <div class="muted">task: ${{esc(c.task_id)}} &rarr; persona: ${{esc(c.target_actor)}}</div>
      <div style="margin-top:4px">Q: ${{esc(c.question || '')}}</div>
      ${{c.reply ? `<div style="margin-top:4px;color:#86efac">A: ${{esc(c.reply)}} <button class="secondary" data-ans="${{esc(c.reply)}}" onclick="navigator.clipboard.writeText(this.dataset.ans)">Copy Reply</button></div>` : '<div class="muted" style="margin-top:4px">Awaiting live persona deliberation...</div>'}}
    </div>`).join('') : 'No consultations opened yet.';
  }} catch (err) {{
    document.getElementById('tasks').textContent = 'Error loading state: ' + err;
  }}
}}
document.getElementById('consultBtn').addEventListener('click', async () => {{
  const el = document.getElementById('consultStatus');
  el.textContent = 'Consulting live persona...';
  const r = await fetch('/workcell/api/consult', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{
      task_id: document.getElementById('cTaskId').value.trim(),
      target_persona: document.getElementById('cPersona').value.trim(),
      question: document.getElementById('cQuestion').value.trim()
    }})
  }});
  el.textContent = JSON.stringify(await r.json(), null, 2);
  refresh();
}});
document.getElementById('progressBtn').addEventListener('click', async () => {{
  const el = document.getElementById('deliverStatus');
  const r = await fetch('/workcell/api/progress', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{
      task_id: document.getElementById('dTaskId').value.trim(),
      milestone: document.getElementById('dSummary').value.trim()
    }})
  }});
  el.textContent = JSON.stringify(await r.json(), null, 2);
  refresh();
}});
document.getElementById('completeBtn').addEventListener('click', async () => {{
  const el = document.getElementById('deliverStatus');
  const r = await fetch('/workcell/api/complete', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{
      task_id: document.getElementById('dTaskId').value.trim(),
      summary: document.getElementById('dSummary').value.trim(),
      artifacts: []
    }})
  }});
  el.textContent = JSON.stringify(await r.json(), null, 2);
  refresh();
}});
refresh();
setInterval(refresh, 1500);
</script>
</body>
</html>"#
    )
}

async fn write_all_with_timeout(stream: &mut TcpStream, bytes: &[u8]) {
    let _ = tokio::time::timeout(HTTP_WRITE_TIMEOUT, async {
        stream.write_all(bytes).await?;
        stream.flush().await
    })
    .await;
}

async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    extra_headers: &str,
) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    write_all_with_timeout(stream, resp.as_bytes()).await;
}

async fn write_http_empty(stream: &mut TcpStream, status: u16, extra_headers: &str) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n{extra_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    write_all_with_timeout(stream, resp.as_bytes()).await;
}

async fn write_http_head(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    content_length: usize,
    extra_headers: &str,
) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {content_length}\r\nConnection: close\r\n\r\n"
    );
    write_all_with_timeout(stream, resp.as_bytes()).await;
}

async fn write_http_no_store(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    extra_headers: &str,
) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nPragma: no-cache\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    write_all_with_timeout(stream, resp.as_bytes()).await;
}

async fn write_http_redirect(stream: &mut TcpStream, location: &str, extra_headers: &str) {
    let resp = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nCache-Control: no-store\r\n{extra_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    write_all_with_timeout(stream, resp.as_bytes()).await;
}

async fn write_http_unauthorized(
    stream: &mut TcpStream,
    resource_metadata_url: &str,
    message: &str,
    extra_headers: &str,
) {
    let body = json!({
        "error": "invalid_token",
        "error_description": message
    })
    .to_string();
    let resp = format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nWWW-Authenticate: Bearer resource_metadata=\"{resource_metadata_url}\", scope=\"{DEFAULT_OAUTH_SCOPE}\"\r\nCache-Control: no-store\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    write_all_with_timeout(stream, resp.as_bytes()).await;
}

fn handle_workspace_list_tool(
    workspace_root: &Path,
    bearer: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let task_id = args.get("task_id").and_then(Value::as_str);
    let workdir = workcell::resolve_authorized_task_workdir(
        &store.db,
        task_id,
        bearer,
        gateway_verified,
    )
    .map_err(|e| e.to_string())?;
    let sub_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
    let recursive = args.get("recursive").and_then(Value::as_bool).unwrap_or(true);
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .unwrap_or(if recursive { 3 } else { 1 })
        .clamp(1, 4) as usize;
    let max_entries = args
        .get("max_entries")
        .and_then(Value::as_u64)
        .unwrap_or(150)
        .clamp(1, 200) as usize;
    let canon_root = std::fs::canonicalize(&workdir).map_err(|e| e.to_string())?;
    let scan_root = if sub_path.is_empty() || sub_path == "." {
        canon_root.clone()
    } else {
        let p = Path::new(sub_path);
        if p.is_absolute()
            || p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            || crate::secret_hygiene::is_sensitive_workspace_filename(sub_path)
        {
            return Err("path denied (outside working directory or sensitive)".to_owned());
        }
        let target = std::fs::canonicalize(canon_root.join(p))
            .map_err(|e| format!("cannot resolve path '{sub_path}': {e}"))?;
        let rel = target
            .strip_prefix(&canon_root)
            .map_err(|_| "path escapes working directory".to_owned())?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if !rel_str.is_empty() {
            let has_hidden = rel.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::Normal(s) if s.to_string_lossy().starts_with('.')
                )
            });
            if has_hidden || crate::secret_hygiene::is_sensitive_workspace_filename(&rel_str) {
                return Err("path denied (outside working directory or sensitive)".to_owned());
            }
        }
        target
    };
    let entries = workcell::list_workspace_files_bounded(&canon_root, &scan_root, max_depth, max_entries);
    Ok(json!({
        "working_directory": canon_root.display().to_string(),
        "count": entries.len(),
        "entries": entries,
    }))
}

fn handle_workspace_search_tool(
    workspace_root: &Path,
    bearer: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "query is required".to_owned())?;
    let store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let task_id = args.get("task_id").and_then(Value::as_str);
    let workdir = workcell::resolve_authorized_task_workdir(
        &store.db,
        task_id,
        bearer,
        gateway_verified,
    )
    .map_err(|e| e.to_string())?;
    let canon_root = std::fs::canonicalize(&workdir).map_err(|e| e.to_string())?;
    let path_prefix = args
        .get("path_prefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .trim_start_matches("./");
    let max_matches = args
        .get("max_matches")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 50) as usize;
    let query_low = query.to_ascii_lowercase();
    let files = workcell::list_workspace_files_bounded(&canon_root, &canon_root, 4, 250);
    let live = crate::secret_hygiene::collect_live_secrets_for_db(&store.db, &[]);
    let mut matches = Vec::new();
    for rel in files {
        if rel.ends_with('/') {
            continue;
        }
        if !path_prefix.is_empty() && !rel.starts_with(path_prefix) {
            continue;
        }
        let full = canon_root.join(&rel);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        if bytes.iter().take(1024).any(|&b| b == 0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for (idx, line) in text.lines().enumerate() {
            if line.to_ascii_lowercase().contains(&query_low) {
                let snippet: String = line.chars().take(240).collect();
                let redacted = crate::secret_hygiene::redact_text(&snippet, &live).text;
                matches.push(json!({
                    "path": rel,
                    "line": idx + 1,
                    "excerpt": redacted,
                }));
                if matches.len() >= max_matches {
                    break;
                }
            }
        }
        if matches.len() >= max_matches {
            break;
        }
    }
    Ok(json!({
        "query": query,
        "count": matches.len(),
        "matches": matches,
    }))
}

fn handle_workspace_read_tool(
    workspace_root: &Path,
    bearer: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .ok_or_else(|| "path is required".to_owned())?;
    let store = Store::open_lightweight(workspace_root).map_err(|e| e.to_string())?;
    let task_id = args.get("task_id").and_then(Value::as_str);
    let workdir = workcell::resolve_authorized_task_workdir(
        &store.db,
        task_id,
        bearer,
        gateway_verified,
    )
    .map_err(|e| e.to_string())?;
    let canon_root = std::fs::canonicalize(&workdir).map_err(|e| e.to_string())?;
    let p = Path::new(raw_path);
    if p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("path denied (parent traversal not allowed)".to_owned());
    }
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        canon_root.join(p)
    };
    let canon_target =
        std::fs::canonicalize(&joined).map_err(|e| format!("cannot open '{raw_path}': {e}"))?;
    let rel = canon_target
        .strip_prefix(&canon_root)
        .map_err(|_| "path escapes working directory".to_owned())?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() || crate::secret_hygiene::is_sensitive_workspace_filename(&rel_str) {
        return Err("path denied (sensitive file)".to_owned());
    }
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = opts
        .open(&canon_target)
        .map_err(|e| format!("open failed: {e}"))?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("target is not a regular file".to_owned());
    }
    let mut buf = Vec::new();
    f.take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > 2 * 1024 * 1024 {
        return Err("file exceeds 2 MiB limit".to_owned());
    }
    let text = String::from_utf8(buf).map_err(|_| "file is not valid UTF-8 text".to_owned())?;
    let start_line = args
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(400)
        .clamp(1, 1000) as usize;
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();
    let slice: String = all_lines
        .into_iter()
        .skip(start_line - 1)
        .take(limit)
        .collect::<Vec<_>>()
        .join("\n");
    let live = crate::secret_hygiene::collect_live_secrets_for_db(&store.db, &[]);
    let redacted = crate::secret_hygiene::redact_text(&slice, &live).text;
    Ok(json!({
        "path": rel_str,
        "start_line": start_line,
        "total_lines": total_lines,
        "content": redacted,
    }))
}

fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

#[cfg(test)]
mod workspace_tools_tests {
    use super::*;

    const SAMPLE_OPENAI_KEY: &str = "sk-proj-Ab9Cd8Ef7Gh6Ij5Kl4Mn3Op2Qr1St0UvWx";
    const SAMPLE_GOOGLE_KEY: &str = "AIzaSyB7kL9mN2pQ4rS6tU8vW0xY1zA3bC5dE7f";

    fn setup_workspace_with_active_task() -> (tempfile::TempDir, PathBuf, String, String) {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let state_dir = tmp.path().join("state");
        let workdir = tmp.path().join("project");
        std::fs::create_dir_all(workdir.join("notes")).expect("create notes dir");
        std::fs::create_dir_all(workdir.join(".git/hooks")).expect("create .git/hooks dir");
        std::fs::create_dir_all(workdir.join(".agents/workcells"))
            .expect("create .agents/workcells dir");

        std::fs::write(
            tmp.path().join("outside_secret.txt"),
            "OUTSIDE_SECRET_DATA\n",
        )
        .expect("write outside file");

        std::fs::write(
            workdir.join("README.md"),
            "# Demo Workspace\nSafe project overview.\n",
        )
        .expect("write README.md");
        std::fs::write(
            workdir.join("notes/target.txt"),
            format!(
                "NONCE_VERIFY_42\nopenai={SAMPLE_OPENAI_KEY}\ngoogle={SAMPLE_GOOGLE_KEY}\n"
            ),
        )
        .expect("write notes/target.txt");
        std::fs::write(workdir.join(".env.example"), "API_KEY=replace-me\n")
            .expect("write .env.example");

        std::fs::write(
            workdir.join(".env"),
            "OPENAI_API_KEY=super-secret-env-value-999\n",
        )
        .expect("write .env");
        std::fs::write(
            workdir.join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .expect("write .git/config");
        std::fs::write(
            workdir.join(".git/hooks/pre-commit"),
            "#!/bin/sh\necho hook\n",
        )
        .expect("write .git/hooks/pre-commit");
        std::fs::write(
            workdir.join(".agents/workcells/wc_1.json"),
            r#"{"lease_token":"ap_lease_secret1234567890"}"#,
        )
        .expect("write .agents/workcells/wc_1.json");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                tmp.path().join("outside_secret.txt"),
                workdir.join("escape_link.txt"),
            )
            .expect("create escape symlink");
        }

        let mut task_id = String::new();
        let mut lease_token = String::new();
        let workdir_str = workdir.to_string_lossy().into_owned();
        let _store = Store::create(&state_dir, |tx| {
            crate::neural::store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({ "working_directory": workdir_str }),
                None,
            )?;
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_test" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_test', 'w_test', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let receipt = workcell::dispatch_task(
                tx,
                "w_test",
                "maya",
                "inv_test",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "antigravity".to_owned(),
                    title: Some("Workspace tool verification".to_owned()),
                    brief: "Read workspace files safely".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: None,
                    model: None,
                    parent_task_id: None,
                },
            )?;
            task_id = receipt.task_id;
            lease_token = receipt.lease_token;
            Ok(())
        })
        .expect("create workspace store");

        (tmp, state_dir, task_id, lease_token)
    }

    #[test]
    fn workspace_list_returns_safe_files_and_blocks_traversal_and_sensitive_paths() {
        let (_tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();

        let listed = handle_workspace_list_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id }),
        )
        .expect("workspace list should succeed");
        let entries: Vec<&str> = listed["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(entries.contains(&"README.md"), "got {entries:?}");
        assert!(entries.contains(&"notes/"), "got {entries:?}");
        assert!(entries.contains(&"notes/target.txt"), "got {entries:?}");
        for forbidden in [".env", ".git", ".git/", ".agents", ".agents/", "escape_link.txt"] {
            assert!(
                !entries.iter().any(|e| *e == forbidden || e.starts_with(".git/") || e.starts_with(".agents/")),
                "sensitive or symlink entry leaked in list: {entries:?}"
            );
        }

        for denied in ["..", "../state", ".git", ".git/hooks", ".agents", ".env"] {
            let err = handle_workspace_list_tool(
                &state_dir,
                &lease_token,
                false,
                &json!({ "task_id": task_id, "path": denied }),
            );
            assert!(err.is_err(), "expected workspace_list path '{denied}' to be denied");
        }

        let bad_auth = handle_workspace_list_tool(
            &state_dir,
            "ap_lease_wrong_token",
            false,
            &json!({ "task_id": task_id }),
        );
        assert!(bad_auth.is_err(), "invalid lease token must be rejected");
    }

    #[test]
    fn workspace_search_finds_safe_matches_redacts_secrets_and_skips_sensitive_files() {
        let (_tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();

        let nonce_res = handle_workspace_search_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "query": "NONCE_VERIFY_42" }),
        )
        .expect("workspace search for nonce should succeed");
        assert_eq!(nonce_res["count"], 1);
        assert_eq!(nonce_res["matches"][0]["path"], "notes/target.txt");
        assert_eq!(nonce_res["matches"][0]["line"], 1);

        let openai_res = handle_workspace_search_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "query": "openai=" }),
        )
        .expect("workspace search for openai= should succeed");
        assert_eq!(openai_res["count"], 1);
        let openai_excerpt = openai_res["matches"][0]["excerpt"]
            .as_str()
            .expect("excerpt string");
        assert!(!openai_excerpt.contains(SAMPLE_OPENAI_KEY));
        assert!(openai_excerpt.contains("[REDACTED:open_ai_api_key]"));

        let google_res = handle_workspace_search_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "query": "google=" }),
        )
        .expect("workspace search for google= should succeed");
        assert_eq!(google_res["count"], 1);
        let google_excerpt = google_res["matches"][0]["excerpt"]
            .as_str()
            .expect("excerpt string");
        assert!(!google_excerpt.contains(SAMPLE_GOOGLE_KEY));
        assert!(google_excerpt.contains("[REDACTED:google_api_key]"));

        for hidden_needle in [
            "super-secret-env-value-999",
            "repositoryformatversion",
            "ap_lease_secret1234567890",
            "OUTSIDE_SECRET_DATA",
        ] {
            let hidden = handle_workspace_search_tool(
                &state_dir,
                &lease_token,
                false,
                &json!({ "task_id": task_id, "query": hidden_needle }),
            )
            .expect("workspace search should succeed with 0 matches for hidden files");
            assert_eq!(
                hidden["count"], 0,
                "sensitive/outside needle '{hidden_needle}' must not appear in search results"
            );
        }
    }

    #[test]
    fn workspace_read_redacts_secrets_and_blocks_traversal_symlinks_and_sensitive_paths() {
        let (tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();

        let target = handle_workspace_read_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "path": "notes/target.txt" }),
        )
        .expect("reading notes/target.txt should succeed");
        assert_eq!(target["path"], "notes/target.txt");
        assert_eq!(target["total_lines"], 3);
        let content = target["content"].as_str().expect("content string");
        assert!(content.contains("NONCE_VERIFY_42"));
        assert!(!content.contains(SAMPLE_OPENAI_KEY));
        assert!(!content.contains(SAMPLE_GOOGLE_KEY));
        assert!(content.contains("[REDACTED:open_ai_api_key]"));
        assert!(content.contains("[REDACTED:google_api_key]"));

        let env_template = handle_workspace_read_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "path": ".env.example" }),
        )
        .expect(".env.example template should remain readable");
        assert!(env_template["content"]
            .as_str()
            .unwrap_or("")
            .contains("API_KEY=replace-me"));

        let outside_abs = tmp.path().join("outside_secret.txt").display().to_string();
        for denied in [
            "../outside_secret.txt",
            "notes/../../outside_secret.txt",
            outside_abs.as_str(),
            ".env",
            ".git/config",
            ".git/hooks/pre-commit",
            ".agents/workcells/wc_1.json",
        ] {
            let err = handle_workspace_read_tool(
                &state_dir,
                &lease_token,
                false,
                &json!({ "task_id": task_id, "path": denied }),
            );
            assert!(err.is_err(), "expected workspace_read path '{denied}' to be denied");
        }

        #[cfg(unix)]
        {
            let err = handle_workspace_read_tool(
                &state_dir,
                &lease_token,
                false,
                &json!({ "task_id": task_id, "path": "escape_link.txt" }),
            );
            assert!(err.is_err(), "symlink escaping working directory must be denied");
        }
    }

    #[test]
    fn chrome_extension_origin_validator_and_browser_acp_bridge_loop_work() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(is_valid_chrome_extension_origin(
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
        ));
        assert!(!is_valid_chrome_extension_origin("https://evil.example"));
        assert!(!is_valid_chrome_extension_origin("chrome-extension://short"));
        assert!(!is_valid_chrome_extension_origin(
            "chrome-extension://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
        ));
        assert!(!is_valid_chrome_extension_origin(
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/path"
        ));

        let (tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let manifest_dir = state_dir.join(".agents").join("workcells");
        std::fs::create_dir_all(&manifest_dir).expect("create manifest dir");
        std::fs::write(
            manifest_dir.join(format!("{task_id}.json")),
            json!({
                "task_id": task_id,
                "mode": "notebook",
                "lease_token": lease_token,
            })
            .to_string(),
        )
        .expect("write task manifest");

        let hb = update_browser_bridge_heartbeat(
            &state_dir,
            &json!({
                "bridge_id": "test-ext",
                "browser": "Chrome 159",
                "extension_version": "0.1.0",
                "active_gemini_tabs": 2,
                "detected_model": "Gemini Ultra · 3.1 Pro"
            }),
        );
        assert!(hb.connected);
        assert!(is_browser_bridge_connected(&state_dir));

        let claim = handle_browser_claim(
            &state_dir,
            18090,
            &json!({
                "task_id": task_id,
                "mode": "notebook",
                "model_id": "gemini-ultra-pro",
                "model_name": "Gemini Ultra · 3.1 Pro"
            }),
        )
        .expect("browser claim succeeds");
        assert_eq!(claim["ok"], true);
        assert_eq!(claim["mode"], "notebook");
        assert!(claim["acp_bootstrap_prompt"]
            .as_str()
            .unwrap_or("")
            .contains("<acp_call>"));

        let after_claim = crate::neural::live::read_workcell(&state_dir, &task_id)
            .expect("live progress after claim");
        assert!(
            after_claim.live_preview.is_none(),
            "claim banner must live in live_reasoning, not live_preview"
        );
        assert!(after_claim
            .live_reasoning
            .as_deref()
            .unwrap_or("")
            .contains("claimed"));
        assert_eq!(
            after_claim.workcell_execution_transport.as_deref(),
            Some("chrome_extension")
        );

        let stream = handle_browser_stream(
            &state_dir,
            &json!({
                "task_id": task_id,
                "delta": "Analyzing workspace architecture live...",
                "is_thought": false,
                "model_id": "gemini-ultra-pro",
                "model_name": "Gemini Ultra · 3.1 Pro"
            }),
        )
        .expect("browser stream succeeds");
        assert_eq!(stream["ok"], true);

        let live = crate::neural::live::read_workcell(&state_dir, &task_id)
            .expect("live workcell progress written");
        assert_eq!(
            live.workcell_model_name.as_deref(),
            Some("Gemini Ultra · 3.1 Pro")
        );
        assert_eq!(
            live.workcell_execution_transport.as_deref(),
            Some("chrome_extension")
        );
        let preview_text = live.live_preview.as_deref().unwrap_or("");
        assert!(preview_text.contains("Analyzing workspace architecture"));
        assert!(
            !preview_text.contains("claimed"),
            "claim banner must not be concatenated onto streamed text delta: {preview_text}"
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let (_tx, mut rx) = watch::channel(0u64);
        let read_res = rt
            .block_on(handle_browser_acp_tool(
                &state_dir,
                &json!({
                    "task_id": task_id,
                    "tool": "personas_workspace_read",
                    "arguments": { "path": "notes/target.txt" }
                }),
                &mut rx,
            ))
            .expect("acp workspace_read succeeds");
        assert_eq!(read_res["ok"], true);
        let content = read_res["result"]["content"].as_str().unwrap_or("");
        assert!(content.contains("NONCE_VERIFY_42"));
        assert!(!content.contains(SAMPLE_OPENAI_KEY));

        let denied_res = rt
            .block_on(handle_browser_acp_tool(
                &state_dir,
                &json!({
                    "task_id": task_id,
                    "tool": "shell_execute",
                    "arguments": { "cmd": "id" }
                }),
                &mut rx,
            ))
            .expect("non-allowlisted returns structured ok=false");
        assert_eq!(denied_res["ok"], false);

        let comp_res = rt
            .block_on(handle_browser_acp_tool(
                &state_dir,
                &json!({
                    "task_id": task_id,
                    "tool": "personas_complete_task",
                    "arguments": { "summary": "Completed via Browser ACP", "artifacts": [] }
                }),
                &mut rx,
            ))
            .expect("acp complete succeeds");
        assert_eq!(comp_res["ok"], true);

        let events = list_browser_acp_events(&state_dir, Some(&task_id), 0);
        assert!(events.iter().any(|e| e.session_update == "session_claimed"));
        assert!(events.iter().any(|e| e.session_update == "agent_message_chunk"));
        assert!(events.iter().any(|e| e.session_update == "tool_call"));
        assert!(events.iter().any(|e| e.session_update == "task_completed"));
    }

    fn raw_http_request(port: u16, raw_req: &str) -> (u16, String, String) {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set timeout");
        stream.write_all(raw_req.as_bytes()).expect("write req");
        let _ = stream.flush();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf).into_owned();
        let (hdrs, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = hdrs
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, hdrs.to_owned(), body.to_owned())
    }

    #[test]
    fn discover_live_workspace_gateway_reuses_cross_process_without_clobbering_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws_a = tmp.path().join("ws_a");
        let ws_b = tmp.path().join("ws_b");
        std::fs::create_dir_all(&ws_a).expect("ws_a");
        std::fs::create_dir_all(&ws_b).expect("ws_b");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: ws_a.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_external_secret_123".to_owned()),
                },
            ))
            .expect("spawn external gateway");
        let port = handle.port();

        let ep_a = endpoint_for_port(&canonical_workspace_key(&ws_a), port, "ap_boot_external_secret_123");
        write_workspace_gateway_meta(&canonical_workspace_key(&ws_a), &ep_a)
            .expect("write gateway meta");
        crate::protocol::acp::write_workspace_agents_mcp_config(
            &ws_a,
            &ep_a.mcp_url,
            "ap_boot_external_secret_123",
        )
        .expect("write mcp_config.json");

        assert!(
            probe_workspace_mcp_gateway(port, &ws_b).is_none(),
            "probe must reject gateway owned by a different workspace"
        );
        let probed = probe_workspace_mcp_gateway(port, &ws_a).expect("probe should match ws_a");
        assert_eq!(probed.port, port);
        assert_eq!(probed.lease_token, "ap_boot_external_secret_123");

        let discovered = discover_live_workspace_gateway(&ws_a)
            .expect("discover_live_workspace_gateway should find cross-process gateway");
        assert_eq!(discovered.port, port);
        assert_eq!(discovered.lease_token, "ap_boot_external_secret_123");

        let ensured = ensure_workspace_mcp_gateway(&ws_a).expect("ensure should reuse live gateway");
        assert_eq!(ensured.port, port);
        assert_eq!(ensured.lease_token, "ap_boot_external_secret_123");
        let cfg_on_disk =
            std::fs::read_to_string(ws_a.join(".agents").join("mcp_config.json")).expect("read cfg");
        assert!(
            cfg_on_disk.contains("ap_boot_external_secret_123"),
            "ensure_workspace_mcp_gateway must not clobber existing mcp_config.json"
        );

        handle.shutdown();
    }

    #[test]
    fn browser_bridge_status_persists_to_disk_with_60s_ttl() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let ws_live = tmp.path().join("ws_live");
        let ws_disk = tmp.path().join("ws_disk");
        let ws_stale = tmp.path().join("ws_stale");
        std::fs::create_dir_all(&ws_live).expect("ws_live");
        std::fs::create_dir_all(&ws_disk).expect("ws_disk");
        std::fs::create_dir_all(&ws_stale).expect("ws_stale");

        let gen_before = browser_bridge_generation();
        let hb = update_browser_bridge_heartbeat(
            &ws_live,
            &json!({
                "bridge_id": "ext-disk-1",
                "browser": "Chrome 160",
                "extension_version": "0.2.0",
                "active_gemini_tabs": 1,
                "detected_model": "Gemini 3.1 Pro"
            }),
        );
        assert!(hb.connected);
        assert!(browser_bridge_generation() > gen_before);
        assert!(ws_live
            .join(".agents")
            .join("browser_bridge_status.json")
            .is_file());

        let now_s = crate::neural::now();
        let disk_only = BrowserBridgeStatus {
            connected: true,
            bridge_id: Some("ext-other-proc".to_owned()),
            browser: Some("Chrome 160".to_owned()),
            extension_version: Some("0.2.0".to_owned()),
            active_gemini_tabs: 2,
            detected_model: Some("Gemini Ultra · Thinking".to_owned()),
            last_heartbeat_unix: now_s - 35,
            active_sessions: Vec::new(),
            ..BrowserBridgeStatus::default()
        };
        persist_browser_bridge_status(&canonical_workspace_key(&ws_disk), &disk_only);
        let merged = browser_bridge_status(&ws_disk);
        assert!(
            merged.connected,
            "35s-old disk heartbeat must still be connected under 60s MV3 TTL"
        );
        assert_eq!(merged.bridge_id.as_deref(), Some("ext-other-proc"));
        assert!(check_browser_bridge_connected(&ws_disk, None));

        let stale = BrowserBridgeStatus {
            last_heartbeat_unix: now_s - 120,
            ..disk_only
        };
        persist_browser_bridge_status(&canonical_workspace_key(&ws_stale), &stale);
        assert!(!browser_bridge_status(&ws_stale).connected);
        assert!(!check_browser_bridge_connected(&ws_stale, None));
    }

    #[test]
    fn browser_stream_verifies_lease_and_returns_terminal_abort() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        let bad = handle_browser_stream(
            &state_dir,
            &json!({
                "task_id": task_id,
                "lease_token": "ap_lease_definitely_wrong",
                "delta": "unauthorized chunk",
                "is_thought": false
            }),
        );
        assert!(bad.is_err(), "stream with invalid lease token must fail");

        let ok = handle_browser_stream(
            &state_dir,
            &json!({
                "task_id": task_id,
                "lease_token": lease_token,
                "delta": "authorized chunk",
                "is_thought": false,
                "model_id": "gemini-3.1-pro",
                "model_name": "Gemini 3.1 Pro"
            }),
        )
        .expect("stream with valid lease succeeds");
        assert_eq!(ok["ok"], true);

        let st = Store::open(&state_dir).expect("open store");
        st.db
            .execute(
                "UPDATE delegated_tasks SET status = 'cancelled' WHERE task_id = ?1",
                rusqlite::params![&task_id],
            )
            .expect("mark cancelled");

        let bad_term = handle_browser_stream(
            &state_dir,
            &json!({
                "task_id": task_id,
                "lease_token": "ap_lease_wrong_on_cancelled",
                "delta": "late chunk"
            }),
        );
        assert!(
            bad_term.is_err(),
            "terminal stream with wrong lease must still be rejected"
        );

        let term = handle_browser_stream(
            &state_dir,
            &json!({
                "task_id": task_id,
                "lease_token": lease_token,
                "delta": "late chunk"
            }),
        )
        .expect("terminal stream with valid lease returns structured abort");
        assert_eq!(term["ok"], true);
        assert_eq!(term["ignored"], true);
        assert_eq!(term["abort"], true);
        assert_eq!(term["cancelled"], true);
        assert_eq!(term["task_status"], "cancelled");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let (_tx, mut rx) = watch::channel(0u64);
        let tool_abort = rt
            .block_on(handle_browser_acp_tool(
                &state_dir,
                &json!({
                    "task_id": task_id,
                    "lease_token": lease_token,
                    "tool": "personas_workspace_list",
                    "arguments": {}
                }),
                &mut rx,
            ))
            .expect("acp-tool on cancelled task returns structured abort");
        assert_eq!(tool_abort["ok"], false);
        assert_eq!(tool_abort["abort"], true);
        assert_eq!(tool_abort["task_status"], "cancelled");
    }

    struct ScopedTestEnv {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl ScopedTestEnv {
        fn new() -> Self {
            Self { saved: Vec::new() }
        }

        fn set<V: AsRef<std::ffi::OsStr>>(&mut self, key: &'static str, val: V) {
            if !self.saved.iter().any(|(k, _)| *k == key) {
                self.saved.push((key, std::env::var_os(key)));
            }
            std::env::set_var(key, val);
        }

        #[allow(dead_code)]
        fn remove(&mut self, key: &'static str) {
            if !self.saved.iter().any(|(k, _)| *k == key) {
                self.saved.push((key, std::env::var_os(key)));
            }
            std::env::remove_var(key);
        }
    }

    impl Drop for ScopedTestEnv {
        fn drop(&mut self) {
            for (key, prev) in self.saved.iter().rev() {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn http_fail_cors_pna_oauth_basic_non_loopback_auth_and_heartbeat_work() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        crate::neural::live::write_workcell_progress(
            &state_dir,
            &task_id,
            "gemini_web_tasks",
            10,
            None,
            Some("Thinking...".to_owned()),
            Some(crate::neural::live::LivePreviewKind::Thinking),
        );

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir.clone(),
                    public_base_url: Some("https://demo.trycloudflare.com".to_owned()),
                    allowed_public_hosts: vec!["demo.trycloudflare.com".to_owned()],
                    bootstrap_bearer_token: Some("ap_boot_test_secret".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        // 1. OPTIONS /workcell/* rejects https://gemini.google.com and mismatched loopback port with 403 and no CORS/PNA
        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "OPTIONS /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://gemini.google.com\r\nAccess-Control-Request-Private-Network: true\r\n\r\n"
            ),
        );
        assert_eq!(st, 403);
        assert!(!hdrs.contains("Access-Control-Allow-Origin"));
        assert!(!hdrs.contains("Access-Control-Allow-Private-Network"));

        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "OPTIONS /workcell/api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:19999\r\n\r\n"
            ),
        );
        assert_eq!(st, 403);
        assert!(!hdrs.contains("Access-Control-Allow-Origin"));

        // 2. Valid Chrome extension preflight gets 204 + PNA + full Vary
        let ext_origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";
        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "OPTIONS /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {ext_origin}\r\nAccess-Control-Request-Headers: content-type, x-ai-personas-bridge\r\nAccess-Control-Request-Private-Network: true\r\n\r\n"
            ),
        );
        assert_eq!(st, 204);
        assert!(hdrs.contains("Access-Control-Allow-Private-Network: true"));
        assert!(hdrs.contains("Access-Control-Request-Private-Network"));
        assert!(hdrs.contains("X-Session"));

        // 3. Unknown /workcell/api/* returns 404 JSON
        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/unknown-route HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 404);
        let v: Value = serde_json::from_str(&body).expect("404 json");
        assert_eq!(v["ok"], false);

        // 4. HEAD /healthz & GET /healthz identity
        let (st, _, body) = raw_http_request(
            port,
            &format!("HEAD /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        assert!(body.is_empty());

        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let hz: Value = serde_json::from_str(&body).expect("healthz json");
        assert_eq!(hz["ok"], true);
        assert_eq!(hz["port"], port);
        assert!(hz["workspace_root"].as_str().is_some());

        let (st, _, body) = raw_http_request(
            port,
            "GET /healthz HTTP/1.1\r\nHost: demo.trycloudflare.com\r\n\r\n",
        );
        assert_eq!(st, 200);
        assert_eq!(body, r#"{"ok":true}"#);

        // 5. POST /workcell/api/fail rejects bad lease, succeeds with valid lease, cleans .stream-wc-*
        let bad_fail_body = json!({
            "task_id": task_id,
            "lease_token": "ap_lease_wrong",
            "error": "nope"
        })
        .to_string();
        let (st, _, _) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/fail HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{bad_fail_body}",
                bad_fail_body.len()
            ),
        );
        assert_eq!(st, 400);

        let fail_body = json!({
            "task_id": task_id,
            "lease_token": lease_token,
            "no_failover": true,
            "error": "Gemini tab crashed mid-turn"
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/fail HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{fail_body}",
                fail_body.len()
            ),
        );
        assert_eq!(st, 200, "POST /workcell/api/fail body: {body}");
        let fail_val: Value = serde_json::from_str(&body).expect("fail json");
        assert_eq!(fail_val["ok"], true);
        assert_eq!(fail_val["status"], "failed");
        assert!(crate::neural::live::read_workcell(&state_dir, &task_id).is_none());
        let events = list_browser_acp_events(&state_dir, Some(&task_id), 0);
        assert!(events.iter().any(|e| e.session_update == "task_failed"));

        // 6. POST /workcell/api/bridge/heartbeat reports terminal active_sessions in cancelled_tasks
        let hb_body = json!({
            "bridge_id": "ext-hb",
            "active_sessions": [{ "task_id": task_id, "mode": "task", "phase": "streaming" }]
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{hb_body}",
                hb_body.len()
            ),
        );
        assert_eq!(st, 200);
        let hb_val: Value = serde_json::from_str(&body).expect("hb json");
        assert!(hb_val["workspace_root"].as_str().is_some());
        assert!(hb_val["pid"].as_u64().is_some());
        let cancelled = hb_val["cancelled_tasks"].as_array().expect("cancelled_tasks array");
        assert!(cancelled
            .iter()
            .any(|c| c["task_id"] == task_id && c["status"] == "failed"));

        // 7. OAuth 2.1 DCR (201 Created) + PKCE + Authorization: Basic + non-loopback Bearer enforcement
        let dcr_body = json!({
            "redirect_uris": ["https://client.example/cb"],
            "token_endpoint_auth_method": "client_secret_basic",
            "scope": "workcell:consult workcell:status"
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /oauth/register HTTP/1.1\r\nHost: demo.trycloudflare.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{dcr_body}",
                dcr_body.len()
            ),
        );
        assert_eq!(st, 201);
        let dcr: Value = serde_json::from_str(&body).expect("dcr json");
        let cid = dcr["client_id"].as_str().expect("client_id");
        let csec = dcr["client_secret"].as_str().expect("client_secret");

        let verifier = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        use base64::Engine as _;
        use sha2::{Digest, Sha256};
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "GET /oauth/authorize?response_type=code&client_id={cid}&redirect_uri=https%3A%2F%2Fclient.example%2Fcb&code_challenge={challenge}&code_challenge_method=S256 HTTP/1.1\r\nHost: demo.trycloudflare.com\r\n\r\n"
            ),
        );
        assert_eq!(st, 302);
        let loc = hdrs
            .lines()
            .find_map(|l| l.strip_prefix("Location: "))
            .expect("Location header");
        let parsed_loc = Url::parse(loc.trim()).expect("parse redirect");
        let code = parsed_loc
            .query_pairs()
            .find_map(|(k, v)| (k == "code").then(|| v.into_owned()))
            .expect("auth code");

        let basic_cred =
            base64::engine::general_purpose::STANDARD.encode(format!("{cid}:{csec}"));
        let token_form = format!(
            "grant_type=authorization_code&code={code}&redirect_uri=https%3A%2F%2Fclient.example%2Fcb&code_verifier={verifier}"
        );
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /oauth/token HTTP/1.1\r\nHost: demo.trycloudflare.com\r\nAuthorization: Basic {basic_cred}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{token_form}",
                token_form.len()
            ),
        );
        assert_eq!(st, 200, "token response: {body}");
        let tok: Value = serde_json::from_str(&body).expect("token json");
        let access_token = tok["access_token"].as_str().expect("access_token");

        // Non-loopback initialize without Bearer returns 401 + WWW-Authenticate with scope
        let init_rpc = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}).to_string();
        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "POST /mcp/ HTTP/1.1\r\nHost: demo.trycloudflare.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{init_rpc}",
                init_rpc.len()
            ),
        );
        assert_eq!(st, 401);
        assert!(hdrs.contains("scope=\"workcell:consult workcell:status\""));

        // Non-loopback GET /mcp without Bearer also returns 401
        let (st, hdrs, _) = raw_http_request(
            port,
            "GET /mcp HTTP/1.1\r\nHost: demo.trycloudflare.com\r\n\r\n",
        );
        assert_eq!(st, 401);
        assert!(hdrs.contains("resource_metadata="));

        // Non-loopback initialize WITH OAuth Bearer succeeds
        let (st, _, _) = raw_http_request(
            port,
            &format!(
                "POST /mcp/ HTTP/1.1\r\nHost: demo.trycloudflare.com\r\nAuthorization: Bearer {access_token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{init_rpc}",
                init_rpc.len()
            ),
        );
        assert_eq!(st, 200);

        handle.shutdown();
    }

    #[test]
    fn circuit_breaker_persists_across_disk_reload_heartbeats_and_http_cooldown_route() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let ws = tmp.path().join("ws_cb");
        std::fs::create_dir_all(&ws).expect("ws_cb");

        assert!(browser_circuit_breaker_state(&ws).is_none());
        assert_eq!(browser_cooldown_remaining_secs(&ws, 25), 0);

        // Record task activity and verify inter-task cooldown calculation
        record_browser_task_activity(&ws);
        let rem = browser_cooldown_remaining_secs(&ws, 25);
        assert!(
            (20..=25).contains(&rem),
            "expected ~25s cooldown, got {rem}"
        );
        assert_eq!(browser_cooldown_remaining_secs(&ws, 0), 0);

        // Trigger circuit breaker (clamped 60..=7200) and verify heartbeat preserves both breaker and last_browser_task_unix
        let gen_before = browser_bridge_generation();
        let until = trigger_browser_circuit_breaker(&ws, 15, "Google unusual traffic detected");
        assert!(until >= crate::neural::now() + 55);
        assert!(browser_bridge_generation() > gen_before);

        let hb = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-cb-1",
                "browser": "Chrome 160",
                "extension_version": "0.3.0",
                "active_gemini_tabs": 1
            }),
        );
        assert!(hb.connected);
        assert_eq!(hb.circuit_breaker_until_unix, until);
        assert_eq!(
            hb.circuit_breaker_reason.as_deref(),
            Some("Google unusual traffic detected")
        );
        assert!(hb.last_browser_task_unix > 0);

        // Drop in-memory entry to simulate cold restart / disk reload
        let key = canonical_workspace_key(&ws);
        if let Some(map) = BROWSER_BRIDGE_STATES.get() {
            if let Ok(mut guard) = map.lock() {
                guard.remove(&key);
            }
        }
        let reloaded = browser_circuit_breaker_state(&ws)
            .expect("circuit breaker must reload from browser_bridge_status.json");
        assert_eq!(reloaded.0, until);
        assert_eq!(reloaded.1, "Google unusual traffic detected");
        assert!(browser_bridge_status(&ws).last_browser_task_unix > 0);

        // Heartbeat after cold reload must still preserve circuit breaker & last_browser_task_unix
        let hb2 = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-cb-1",
                "active_gemini_tabs": 1
            }),
        );
        assert_eq!(hb2.circuit_breaker_until_unix, until);
        assert!(hb2.last_browser_task_unix > 0);

        // Clear circuit breaker preserves heartbeat and last_browser_task_unix while resetting breaker
        clear_browser_circuit_breaker(&ws);
        assert!(browser_circuit_breaker_state(&ws).is_none());
        let after_clear = browser_bridge_status(&ws);
        assert_eq!(after_clear.circuit_breaker_until_unix, 0);
        assert!(after_clear.circuit_breaker_reason.is_none());
        assert!(after_clear.circuit_breaker_cleared_at_unix > 0);
        assert!(after_clear.connected);
        assert!(after_clear.last_browser_task_unix > 0);

        // Test HTTP POST /workcell/api/bridge/cooldown, GET /status, POST /heartbeat, and /fail auto-trigger
        let (_tmp2, state_dir, task_id, lease_token) = setup_workspace_with_active_task();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_cb_test".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        let cd_body = json!({
            "cooldown_secs": 300,
            "reason": "reCAPTCHA gate triggered"
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/cooldown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{cd_body}",
                cd_body.len()
            ),
        );
        assert_eq!(st, 200, "cooldown body: {body}");
        let cd_val: Value = serde_json::from_str(&body).expect("cooldown json");
        assert_eq!(cd_val["ok"], true);
        let cd_until = cd_val["circuit_breaker_until_unix"].as_i64().unwrap_or(0);
        assert!(cd_until > crate::neural::now());
        assert_eq!(cd_val["reason"], "reCAPTCHA gate triggered");

        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let st_val: Value = serde_json::from_str(&body).expect("status json");
        assert_eq!(st_val["circuit_breaker_until_unix"], cd_until);
        assert_eq!(st_val["circuit_breaker_reason"], "reCAPTCHA gate triggered");
        assert!(st_val["browser_budget"].is_object());
        assert_eq!(st_val["max_browser_concurrency"], 1);

        let hb_req = json!({ "bridge_id": "ext-http-cb", "active_gemini_tabs": 1 }).to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{hb_req}",
                hb_req.len()
            ),
        );
        assert_eq!(st, 200);
        let hb_val: Value = serde_json::from_str(&body).expect("hb json");
        assert_eq!(hb_val["circuit_breaker_until_unix"], cd_until);
        assert_eq!(hb_val["circuit_breaker_reason"], "reCAPTCHA gate triggered");
        assert!(hb_val["browser_budget"].is_object());
        assert_eq!(hb_val["max_browser_concurrency"], 1);

        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let st_after_hb: Value = serde_json::from_str(&body).expect("status after hb json");
        assert_eq!(st_after_hb["bridge"]["connected"], true);
        assert_eq!(st_after_hb["bridge"]["active_gemini_tabs"], 1);
        assert_eq!(
            st_after_hb["bridge"]["circuit_breaker_until_unix"],
            st_after_hb["circuit_breaker_until_unix"]
        );

        // Chrome 142+ Local Network Access preflight header must emit PNA allow header.
        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "OPTIONS /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\nAccess-Control-Request-Method: GET\r\nAccess-Control-Request-Headers: x-ai-personas-bridge\r\nAccess-Control-Request-Local-Network: true\r\n\r\n"
            ),
        );
        assert_eq!(st, 204);
        assert!(
            hdrs.to_ascii_lowercase()
                .contains("access-control-allow-private-network: true"),
            "expected PNA allow header for Chrome 142+ LNA preflight, got: {hdrs}"
        );

        let clr_body = json!({ "clear": true }).to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/cooldown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{clr_body}",
                clr_body.len()
            ),
        );
        assert_eq!(st, 200);
        let clr_val: Value = serde_json::from_str(&body).expect("clear json");
        assert_eq!(clr_val["ok"], true);
        assert_eq!(clr_val["circuit_breaker_until_unix"], 0);
        assert!(clr_val["circuit_breaker_cleared_at_unix"].as_i64().unwrap_or(0) > 0);
        assert!(browser_circuit_breaker_state(&state_dir).is_none());

        // POST /workcell/api/fail with unusual traffic reason automatically triggers circuit breaker
        let fail_body = json!({
            "task_id": task_id,
            "lease_token": lease_token,
            "no_failover": true,
            "error": "Our systems have detected unusual traffic from your computer network (/sorry)"
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/fail HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{fail_body}",
                fail_body.len()
            ),
        );
        assert_eq!(st, 200, "fail body: {body}");
        assert!(
            browser_circuit_breaker_state(&state_dir).is_some(),
            "POST /workcell/api/fail with unusual traffic must trigger circuit breaker"
        );

        handle.shutdown();
    }

    #[test]
    fn collect_pending_browser_tasks_enforces_circuit_breaker_and_bounded_slots() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(parse_browser_max_concurrency(None), 1);
        assert_eq!(parse_browser_max_concurrency(Some("0")), 1);
        assert_eq!(parse_browser_max_concurrency(Some("2")), 1);
        assert_eq!(parse_browser_max_concurrency(Some("9")), 1);
        assert_eq!(parse_browser_max_concurrency(Some("bad")), 1);

        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut tid1 = String::new();
        let mut tid2 = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_poll" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_p1', 'w_poll', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let r1 = workcell::dispatch_task(
                tx,
                "w_poll",
                "maya",
                "inv_p1",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("First browser task".to_owned()),
                    brief: "Oldest queued task".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            let r2 = workcell::dispatch_task(
                tx,
                "w_poll",
                "alex",
                "inv_p1",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_agent".to_owned(),
                    title: Some("Second browser task".to_owned()),
                    brief: "Newer queued task".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("agent".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            // Mark both queued with deterministic created timestamps (tid1 older than tid2)
            tx.execute(
                "UPDATE delegated_tasks SET status='queued', created=?2, updated=?2 WHERE task_id=?1",
                rusqlite::params![r1.task_id, ts - 10],
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='queued', created=?2, updated=?2 WHERE task_id=?1",
                rusqlite::params![r2.task_id, ts - 5],
            )?;
            tid1 = r1.task_id;
            tid2 = r2.task_id;
            Ok(())
        })
        .expect("create store");

        // Under default max_concurrency=1, returns at most 1 queued task (oldest first)
        let pending = collect_pending_browser_tasks(&state_dir).expect("collect pending");
        assert_eq!(pending.len(), 1, "expected 1 oldest queued task, got {pending:?}");
        assert_eq!(pending[0]["task_id"], tid1);

        // While circuit breaker is active, returns empty immediately
        trigger_browser_circuit_breaker(&state_dir, 600, "Too many requests");
        let during_cb = collect_pending_browser_tasks(&state_dir).expect("collect during cb");
        assert!(during_cb.is_empty(), "must return empty during circuit breaker");
        clear_browser_circuit_breaker(&state_dir);

        // Once tid1 is running under chrome_extension, returns empty while 1 extension task is active
        let st = Store::open(&state_dir).expect("open store");
        st.db
            .execute(
                "UPDATE delegated_tasks SET status='running', execution_transport='chrome_extension' WHERE task_id=?1",
                rusqlite::params![&tid1],
            )
            .expect("mark tid1 running");
        let while_running = collect_pending_browser_tasks(&state_dir).expect("collect while running");
        assert!(
            while_running.is_empty(),
            "must return empty while chrome_extension task occupies the single slot: {while_running:?}"
        );

        // Completing tid1 frees the slot for tid2
        st.db
            .execute(
                "UPDATE delegated_tasks SET status='completed' WHERE task_id=?1",
                rusqlite::params![&tid1],
            )
            .expect("complete tid1");
        let next_pending = collect_pending_browser_tasks(&state_dir).expect("collect next");
        assert_eq!(next_pending.len(), 1);
        assert_eq!(next_pending[0]["task_id"], tid2);

        // Exhausting the 6/hr browser budget in fabric.sqlite suppresses pending dispatch
        let reg = crate::fabric::FabricRegistry::open(&fabric_db).expect("open fabric");
        let now_u = crate::fabric::now_unix_secs();
        for i in 0..6 {
            reg.record_browser_dispatch(&format!("wc_cap_{i}"), now_u.saturating_sub(120 + i))
                .expect("record dispatch");
        }
        let budget_blocked =
            collect_pending_browser_tasks(&state_dir).expect("collect when budget exhausted");
        assert!(
            budget_blocked.is_empty(),
            "must return empty when 6/hr browser budget is exhausted: {budget_blocked:?}"
        );
    }

    #[test]
    fn bridge_status_counts_running_and_queued_browser_tasks_accurately() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut tid_browser = String::new();
        let mut lease_browser = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_status" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_st', 'w_status', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let r1 = workcell::dispatch_task(
                tx,
                "w_status",
                "maya",
                "inv_st",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Active browser task".to_owned()),
                    brief: "Run in Gemini browser".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            let r_failover = workcell::dispatch_task(
                tx,
                "w_status",
                "alex",
                "inv_st",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("CLI failover task".to_owned()),
                    brief: "Must not count as active browser task".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='queued' WHERE task_id=?1",
                rusqlite::params![&r1.task_id],
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='running', execution_transport='cli_acp_failover' WHERE task_id=?1",
                rusqlite::params![&r_failover.task_id],
            )?;
            tid_browser = r1.task_id;
            lease_browser = r1.lease_token;
            Ok(())
        })
        .expect("create store");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_status_test".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        assert_eq!(count_active_browser_tasks(&state_dir), (1, 0));
        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let status_queued: Value = serde_json::from_str(&body).expect("status json");
        assert_eq!(status_queued["active_browser_tasks"], 1);
        assert_eq!(status_queued["queued_browser_tasks"], 1);
        assert_eq!(status_queued["running_browser_tasks"], 0);

        let claim = handle_browser_claim(
            &state_dir,
            port,
            &json!({
                "task_id": tid_browser,
                "lease_token": lease_browser,
                "claimant_id": "tab-status-1"
            }),
        )
        .expect("claim succeeds");
        assert_eq!(claim["ok"], true);

        assert_eq!(count_active_browser_tasks(&state_dir), (0, 1));
        assert!(
            collect_pending_browser_tasks(&state_dir)
                .expect("collect pending")
                .is_empty(),
            "slot gating for pending_tasks must remain unchanged while task is running"
        );
        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let status_running: Value = serde_json::from_str(&body).expect("status running json");
        assert!(status_running["active_browser_tasks"].as_u64().unwrap_or(0) >= 1);
        assert_eq!(status_running["active_browser_tasks"], 1);
        assert_eq!(status_running["running_browser_tasks"], 1);
        assert_eq!(status_running["queued_browser_tasks"], 0);

        let complete_body = json!({
            "task_id": tid_browser,
            "lease_token": lease_browser,
            "summary": "Finished browser workcell task",
            "artifacts": []
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/complete HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{complete_body}",
                complete_body.len()
            ),
        );
        assert_eq!(st, 200, "complete body: {body}");

        assert_eq!(count_active_browser_tasks(&state_dir), (0, 0));
        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let status_done: Value = serde_json::from_str(&body).expect("status done json");
        assert_eq!(status_done["active_browser_tasks"], 0);
        assert_eq!(status_done["running_browser_tasks"], 0);
        assert_eq!(status_done["queued_browser_tasks"], 0);

        handle.shutdown();
    }

    #[test]
    fn browser_claim_guard_rejects_duplicate_claimant_allows_same_or_handoff_and_guards_fail() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut tid_ext = String::new();
        let mut lease_ext = String::new();
        let mut tid_ho = String::new();
        let mut lease_ho = String::new();
        let mut tid_cdp = String::new();
        let mut lease_cdp = String::new();
        let mut tid_fo = String::new();
        let mut lease_fo = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_claim_guard" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_cg', 'w_claim_guard', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let mk_input = |title: &str| workcell::WorkcellDispatchInput {
                surface: "gemini_web_tasks".to_owned(),
                title: Some(title.to_owned()),
                brief: format!("Brief for {title}"),
                expected_output: None,
                lease_ttl_secs: Some(600),
                confidential_workspace: false,
                mode: Some("task".to_owned()),
                model: None,
                parent_task_id: None,
            };
            let r_ext = workcell::dispatch_task(
                tx,
                "w_claim_guard",
                "maya",
                "inv_cg",
                None,
                &mk_input("ext task"),
            )?;
            let r_ho = workcell::dispatch_task(
                tx,
                "w_claim_guard",
                "maya",
                "inv_cg",
                None,
                &mk_input("handoff fail task"),
            )?;
            let r_cdp = workcell::dispatch_task(
                tx,
                "w_claim_guard",
                "maya",
                "inv_cg",
                None,
                &mk_input("cdp task"),
            )?;
            let r_fo = workcell::dispatch_task(
                tx,
                "w_claim_guard",
                "maya",
                "inv_cg",
                None,
                &mk_input("failover task"),
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='queued' WHERE task_id=?1",
                rusqlite::params![&r_ext.task_id],
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='queued' WHERE task_id=?1",
                rusqlite::params![&r_ho.task_id],
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='running', execution_transport='chrome_cdp' WHERE task_id=?1",
                rusqlite::params![&r_cdp.task_id],
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='running', execution_transport='cli_acp_failover' WHERE task_id=?1",
                rusqlite::params![&r_fo.task_id],
            )?;
            tid_ext = r_ext.task_id;
            lease_ext = r_ext.lease_token;
            tid_ho = r_ho.task_id;
            lease_ho = r_ho.lease_token;
            tid_cdp = r_cdp.task_id;
            lease_cdp = r_cdp.lease_token;
            tid_fo = r_fo.task_id;
            lease_fo = r_fo.lease_token;
            Ok(())
        })
        .expect("create store");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_cg_test".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        // 1. First claim succeeds and records tab-1 as owner
        let first = handle_browser_claim(
            &state_dir,
            port,
            &json!({
                "task_id": tid_ext,
                "lease_token": lease_ext,
                "claimant_id": "tab-1"
            }),
        )
        .expect("first claim should succeed");
        assert_eq!(first["ok"], true);
        assert_eq!(
            active_browser_claim_owner(&state_dir, &tid_ext).as_deref(),
            Some("tab-1")
        );

        // 2. Duplicate claim with different claimant_id returns 409 already_claimed without clobbering owner
        let dup = handle_browser_claim(
            &state_dir,
            port,
            &json!({
                "task_id": tid_ext,
                "lease_token": lease_ext,
                "claimant_id": "tab-2"
            }),
        )
        .expect_err("duplicate claimant must be rejected");
        assert_eq!(dup.status, 409);
        assert_eq!(dup.body["ok"], false);
        assert_eq!(dup.body["already_claimed"], true);
        assert_eq!(dup.body["conflict"], true);
        assert_eq!(
            active_browser_claim_owner(&state_dir, &tid_ext).as_deref(),
            Some("tab-1")
        );

        // Also verify HTTP 409 over POST /workcell/api/claim
        let dup_http = json!({
            "task_id": tid_ext,
            "lease_token": lease_ext,
            "claimant_id": "tab-2"
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/claim HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{dup_http}",
                dup_http.len()
            ),
        );
        assert_eq!(st, 409);
        let dup_val: Value = serde_json::from_str(&body).expect("409 json");
        assert_eq!(dup_val["already_claimed"], true);
        assert_eq!(dup_val["conflict"], true);

        // 3. Same claimant_id idempotent re-claim succeeds
        let same = handle_browser_claim(
            &state_dir,
            port,
            &json!({
                "task_id": tid_ext,
                "lease_token": lease_ext,
                "claimant_id": "tab-1"
            }),
        )
        .expect("same claimant re-claim should succeed");
        assert_eq!(same["ok"], true);

        // 4. Legitimate handoff from tab-1 to tab-3 succeeds and transfers ownership
        let handoff = handle_browser_claim(
            &state_dir,
            port,
            &json!({
                "task_id": tid_ext,
                "lease_token": lease_ext,
                "claimant_id": "tab-3",
                "handoff_from_claimant_id": "tab-1"
            }),
        )
        .expect("matching handoff should succeed");
        assert_eq!(handoff["ok"], true);
        assert_eq!(
            active_browser_claim_owner(&state_dir, &tid_ext).as_deref(),
            Some("tab-3")
        );

        // 5. Cross-claimant handle_browser_fail from old owner tab-1 returns 409 without failing live task
        let bad_fail = handle_browser_fail(
            &state_dir,
            None,
            &json!({
                "task_id": tid_ext,
                "lease_token": lease_ext,
                "claimant_id": "tab-1",
                "error": "stale parent tab closed"
            }),
        )
        .expect_err("cross-claimant fail must return 409");
        assert_eq!(bad_fail.status, 409);
        assert_eq!(bad_fail.body["conflict"], true);

        // 5b. Omitting claimant_id when an active owner exists must also return 409
        let no_claimant_fail = handle_browser_fail(
            &state_dir,
            None,
            &json!({
                "task_id": tid_ext,
                "lease_token": lease_ext,
                "error": "omitted claimant_id attempt"
            }),
        )
        .expect_err("omitted claimant_id fail must return 409 when active owner exists");
        assert_eq!(no_claimant_fail.status, 409);
        assert_eq!(no_claimant_fail.body["conflict"], true);

        let fail_http = json!({
            "task_id": tid_ext,
            "lease_token": lease_ext,
            "claimant_id": "tab-1",
            "error": "stale parent tab closed"
        })
        .to_string();
        let (st, _, _) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/fail HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{fail_http}",
                fail_http.len()
            ),
        );
        assert_eq!(st, 409);

        let store_check = Store::open(&state_dir).expect("open store");
        let live_status: String = store_check
            .db
            .query_row(
                "SELECT status FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![&tid_ext],
                |r| r.get(0),
            )
            .expect("query status");
        assert_eq!(live_status, "running");

        // 6. Active owner tab-3 failing succeeds and clears active_claims
        let owner_fail = handle_browser_fail(
            &state_dir,
            None,
            &json!({
                "task_id": tid_ext,
                "lease_token": lease_ext,
                "claimant_id": "tab-3",
                "no_failover": true,
                "error": "real owner failure"
            }),
        )
        .expect("real owner fail should succeed");
        assert_eq!(owner_fail["ok"], true);
        assert_eq!(owner_fail["status"], "failed");
        assert!(active_browser_claim_owner(&state_dir, &tid_ext).is_none());

        // 6b. Child tab failing before calling /claim succeeds when handoff_from_claimant_id matches active owner
        handle_browser_claim(
            &state_dir,
            port,
            &json!({
                "task_id": tid_ho,
                "lease_token": lease_ho,
                "claimant_id": "ext-1:tab:1"
            }),
        )
        .expect("parent claim should succeed");
        let bad_ho_fail = handle_browser_fail(
            &state_dir,
            None,
            &json!({
                "task_id": tid_ho,
                "lease_token": lease_ho,
                "claimant_id": "ext-1:tab:2",
                "handoff_from_claimant_id": "ext-1:tab:999",
                "error": "mismatched handoff parent"
            }),
        )
        .expect_err("mismatched handoff_from_claimant_id must return 409");
        assert_eq!(bad_ho_fail.status, 409);
        let child_ho_fail = handle_browser_fail(
            &state_dir,
            None,
            &json!({
                "task_id": tid_ho,
                "lease_token": lease_ho,
                "claimant_id": "ext-1:tab:2",
                "handoff_from_claimant_id": "ext-1:tab:1",
                "no_failover": true,
                "error": "notebook child tab closed before claim"
            }),
        )
        .expect("matching handoff_from_claimant_id fail should succeed");
        assert_eq!(child_ho_fail["ok"], true);
        assert_eq!(child_ho_fail["status"], "failed");
        assert!(active_browser_claim_owner(&state_dir, &tid_ho).is_none());

        // 7. chrome_cdp and cli_acp_failover tasks return 409 without clobbering execution_transport
        for (tid, lease, expected_transport) in [
            (&tid_cdp, &lease_cdp, "chrome_cdp"),
            (&tid_fo, &lease_fo, "cli_acp_failover"),
        ] {
            let conflict = handle_browser_claim(
                &state_dir,
                port,
                &json!({
                    "task_id": tid,
                    "lease_token": lease,
                    "claimant_id": "tab-hijack"
                }),
            )
            .expect_err("non-extension transport must reject browser claim with 409");
            assert_eq!(conflict.status, 409);
            assert_eq!(conflict.body["already_claimed"], true);
            assert_eq!(conflict.body["conflict"], true);
            let db_transport: Option<String> = store_check
                .db
                .query_row(
                    "SELECT execution_transport FROM delegated_tasks WHERE task_id = ?1",
                    rusqlite::params![tid],
                    |r| r.get(0),
                )
                .expect("query transport");
            assert_eq!(db_transport.as_deref(), Some(expected_transport));

            let fail_conflict = handle_browser_fail(
                &state_dir,
                None,
                &json!({
                    "task_id": tid,
                    "lease_token": lease,
                    "claimant_id": "tab-stale",
                    "error": "stale browser tab attempting to fail failover/cdp task"
                }),
            )
            .expect_err("non-extension transport must reject browser fail with 409");
            assert_eq!(fail_conflict.status, 409);
            assert_eq!(fail_conflict.body["conflict"], true);
            let db_status: String = store_check
                .db
                .query_row(
                    "SELECT status FROM delegated_tasks WHERE task_id = ?1",
                    rusqlite::params![tid],
                    |r| r.get(0),
                )
                .expect("query status");
            assert_eq!(db_status, "running");
        }

        handle.shutdown();
    }

    #[test]
    fn heartbeat_filters_stale_sessions_and_prunes_on_complete_and_disconnect() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut tid_live = String::new();
        let mut lease_live = String::new();
        let mut tid_done = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_hb_filter" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_hbf', 'w_hb_filter', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let r_live = workcell::dispatch_task(
                tx,
                "w_hb_filter",
                "maya",
                "inv_hbf",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Live task".to_owned()),
                    brief: "Active streaming session".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            let r_done = workcell::dispatch_task(
                tx,
                "w_hb_filter",
                "alex",
                "inv_hbf",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Completed task".to_owned()),
                    brief: "Already completed".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='completed' WHERE task_id=?1",
                rusqlite::params![&r_done.task_id],
            )?;
            tid_live = r_live.task_id;
            lease_live = r_live.lease_token;
            tid_done = r_done.task_id;
            Ok(())
        })
        .expect("create store");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_hbf_test".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        let hb_body = json!({
            "bridge_id": "ext-filter-test",
            "active_gemini_tabs": 2,
            "active_sessions": [
                { "task_id": tid_live, "mode": "task", "phase": "streaming" },
                { "task_id": tid_live, "mode": "task", "phase": "cancelled" },
                { "task_id": tid_live, "mode": "task", "phase": "tool:personas_complete_task" },
                { "task_id": tid_done, "mode": "task", "phase": "streaming" }
            ]
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{hb_body}",
                hb_body.len()
            ),
        );
        assert_eq!(st, 200, "hb body: {body}");
        let hb_val: Value = serde_json::from_str(&body).expect("hb json");

        let cancelled = hb_val["cancelled_tasks"]
            .as_array()
            .expect("cancelled_tasks array");
        assert!(
            cancelled
                .iter()
                .any(|c| c["task_id"] == tid_done && c["status"] == "completed"),
            "terminal incoming sessions must still be reported in cancelled_tasks: {cancelled:?}"
        );

        let stored = browser_bridge_status(&state_dir);
        assert_eq!(
            stored.active_sessions.len(),
            1,
            "only active non-terminal sessions should be stored: {:?}",
            stored.active_sessions
        );
        assert_eq!(stored.active_sessions[0].task_id, tid_live);
        assert_eq!(stored.active_sessions[0].phase, "streaming");

        // TOCTOU tombstone guard: a task cleared in runtime state must not resurrect via a
        // stale heartbeat even while SQLite still shows it open, unless freshly re-claimed.
        clear_browser_task_runtime_state(&state_dir, &tid_live);
        let stale_hb = update_browser_bridge_heartbeat(
            &state_dir,
            &json!({
                "bridge_id": "ext-filter-test",
                "active_gemini_tabs": 2,
                "active_sessions": [
                    { "task_id": tid_live, "mode": "task", "phase": "streaming" }
                ]
            }),
        );
        assert!(
            stale_hb.active_sessions.is_empty(),
            "recently cleared task must not resurrect as a ghost session: {:?}",
            stale_hb.active_sessions
        );
        set_active_browser_claim(&state_dir, &tid_live, "tab-reclaim");
        let reclaimed_hb = update_browser_bridge_heartbeat(
            &state_dir,
            &json!({
                "bridge_id": "ext-filter-test",
                "active_gemini_tabs": 2,
                "active_sessions": [
                    { "task_id": tid_live, "mode": "task", "phase": "streaming" }
                ]
            }),
        );
        assert_eq!(reclaimed_hb.active_sessions.len(), 1);
        assert_eq!(reclaimed_hb.active_sessions[0].task_id, tid_live);

        // Completing tid_live immediately prunes it from active_sessions
        let comp_body = json!({
            "task_id": tid_live,
            "lease_token": lease_live,
            "summary": "Done",
            "artifacts": []
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/complete HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{comp_body}",
                comp_body.len()
            ),
        );
        assert_eq!(st, 200, "complete body: {body}");
        assert!(
            browser_bridge_status(&state_dir).active_sessions.is_empty(),
            "completed task must be immediately pruned from active_sessions"
        );

        // Disconnected status clears stale active_sessions and zeroes active_gemini_tabs
        let ws_disc = tmp.path().join("ws_disc");
        std::fs::create_dir_all(&ws_disc).expect("ws_disc");
        let stale_status = BrowserBridgeStatus {
            connected: true,
            active_gemini_tabs: 4,
            last_heartbeat_unix: crate::neural::now() - 180,
            active_sessions: vec![BrowserAcpSessionInfo {
                task_id: tid_live.clone(),
                mode: "task".to_owned(),
                phase: "streaming".to_owned(),
                model_name: None,
                tab_url: None,
                stream_bytes: 12,
            }],
            ..BrowserBridgeStatus::default()
        };
        persist_browser_bridge_status(&canonical_workspace_key(&ws_disc), &stale_status);
        let disc = browser_bridge_status(&ws_disc);
        assert!(!disc.connected);
        assert_eq!(disc.active_gemini_tabs, 0);
        assert!(disc.active_sessions.is_empty());

        handle.shutdown();
    }

    #[test]
    fn gateway_meta_cleaned_on_drop_and_stale_file_unlinked_on_rediscovery() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws_meta_cleanup");
        std::fs::create_dir_all(&ws).expect("ws");
        let canon = canonical_workspace_key(&ws);
        let meta_path = canon.join(".agents").join("mcp_gateway.json");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        {
            let handle = rt
                .block_on(spawn_mcp_gateway(
                    0,
                    McpGatewayConfig {
                        workspace_root: ws.clone(),
                        public_base_url: None,
                        allowed_public_hosts: Vec::new(),
                        bootstrap_bearer_token: Some("ap_boot_drop_test".to_owned()),
                    },
                ))
                .expect("spawn gateway");
            let ep = endpoint_for_port(&canon, handle.port(), "ap_boot_drop_test");
            write_workspace_gateway_meta(&canon, &ep).expect("write gateway meta");
            assert!(meta_path.is_file());
        }
        assert!(
            !meta_path.exists(),
            "Drop on McpGatewayHandle must remove owned mcp_gateway.json"
        );

        // ABA double-cleanup guard: after explicit shutdown(), Drop must be a strict no-op
        // and never clobber a rebound gateway's mcp_gateway.json on the same port.
        {
            let handle = rt
                .block_on(spawn_mcp_gateway(
                    0,
                    McpGatewayConfig {
                        workspace_root: ws.clone(),
                        public_base_url: None,
                        allowed_public_hosts: Vec::new(),
                        bootstrap_bearer_token: Some("ap_boot_aba_test".to_owned()),
                    },
                ))
                .expect("spawn aba gateway");
            let ep = endpoint_for_port(&canon, handle.port(), "ap_boot_aba_test");
            write_workspace_gateway_meta(&canon, &ep).expect("write aba meta");
            handle.shutdown();
            assert!(!meta_path.exists(), "explicit shutdown must clean meta");
            write_workspace_gateway_meta(&canon, &ep).expect("rewrite meta for rebound gateway");
            drop(handle);
        }
        assert!(
            meta_path.is_file(),
            "Drop after shutdown() must not clobber rebound mcp_gateway.json"
        );
        let _ = std::fs::remove_file(&meta_path);

        let dead_port = {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind temp port");
            l.local_addr().expect("addr").port()
        };
        std::fs::create_dir_all(canon.join(".agents")).expect("agents dir");
        std::fs::write(
            &meta_path,
            json!({
                "port": dead_port,
                "pid": 999_999_999u64,
                "workspace_root": canon.to_string_lossy(),
            })
            .to_string(),
        )
        .expect("write foreign stale meta");
        {
            let _other_handle = rt
                .block_on(spawn_mcp_gateway(
                    0,
                    McpGatewayConfig {
                        workspace_root: ws.clone(),
                        public_base_url: None,
                        allowed_public_hosts: Vec::new(),
                        bootstrap_bearer_token: Some("ap_boot_foreign_test".to_owned()),
                    },
                ))
                .expect("spawn second gateway");
        }
        assert!(
            meta_path.is_file(),
            "Drop must NOT delete mcp_gateway.json owned by another pid/port"
        );

        assert!(discover_live_workspace_gateway(&ws).is_none());
        assert!(
            !meta_path.exists(),
            "discover_live_workspace_gateway must unlink stale mcp_gateway.json pointing to a dead port"
        );
    }

    #[test]
    fn shutdown_workspace_mcp_gateway_unregisters_cleans_meta_and_releases_port() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ws = tmp.path().join("ws_shutdown");
        std::fs::create_dir_all(&ws).expect("ws");

        let ep = ensure_workspace_mcp_gateway(&ws).expect("ensure gateway");
        assert!(ep.gateway_meta_path.is_file());
        assert_eq!(active_workspace_mcp_url(&ws), Some(ep.mcp_url.clone()));

        shutdown_workspace_mcp_gateway(&ws);
        assert!(
            active_workspace_mcp_url(&ws).is_none(),
            "shutdown_workspace_mcp_gateway must remove entry from WORKSPACE_MCP_GATEWAYS"
        );
        assert!(
            !ep.gateway_meta_path.exists(),
            "shutdown_workspace_mcp_gateway must clean up .agents/mcp_gateway.json"
        );

        let mut released = false;
        for _ in 0..50 {
            if probe_workspace_mcp_gateway(ep.port, &ws).is_none() {
                released = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            released,
            "shutdown_workspace_mcp_gateway must release the listening port"
        );

        // Second call must be a safe, deadlock-free no-op.
        shutdown_workspace_mcp_gateway(&ws);
    }

    #[test]
    fn probe_chrome_cdp_version_queries_http_json_version_for_ws_urls() {
        use std::io::{Read as _, Write as _};
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let port = listener.local_addr().expect("local_addr").port();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let body = r#"{"Browser":"Chrome/159.0.0.0","Protocol-Version":"1.3"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let version = probe_chrome_cdp_version(&format!(
            "ws://127.0.0.1:{port}/devtools/browser/test-id"
        ));
        assert_eq!(version.as_deref(), Some("Chrome/159.0.0.0"));
        let _ = server.join();
    }

    #[cfg(unix)]
    #[test]
    fn browser_extension_fail_atomically_triggers_cli_acp_failover() {
        use std::os::unix::fs::PermissionsExt;

        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state");
        let workdir = tmp.path().join("project");
        let mock_bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&state_dir).expect("state_dir");
        std::fs::create_dir_all(&workdir).expect("workdir");
        std::fs::create_dir_all(&mock_bin_dir).expect("mock_bin_dir");

        let mock_gemini = mock_bin_dir.join("gemini");
        std::fs::write(
            &mock_gemini,
            "#!/bin/sh\nwhile IFS= read -r _line; do :; done\n",
        )
        .expect("write mock gemini");
        std::fs::set_permissions(&mock_gemini, std::fs::Permissions::from_mode(0o755))
            .expect("chmod mock gemini");

        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        env.set(
            "AI_PERSONAS_CUSTOM_ACP_AGENTS",
            tmp.path().join("no_custom_acp_agents.json"),
        );
        env.set("PATH", &mock_bin_dir);
        env.set("GEMINI_CLI_BIN", &mock_gemini);
        env.remove("AGY_BIN");
        env.remove("CODEX_BIN");
        env.remove("OPENCODE_BIN");
        env.remove("CLAUDE_BIN");

        let mut task_id = String::new();
        let mut lease_token = String::new();
        let workdir_str = workdir.to_string_lossy().into_owned();
        let mut store = Store::create(&state_dir, |tx| {
            crate::neural::store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({ "working_directory": workdir_str }),
                None,
            )?;
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_ext_fo" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_fo', 'w_ext_fo', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let r = workcell::dispatch_task(
                tx,
                "w_ext_fo",
                "maya",
                "inv_fo",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Browser failover test".to_owned()),
                    brief: "Verify extension fail atomically transitions to CLI ACP".to_owned(),
                    expected_output: Some("Summary".to_owned()),
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='queued' WHERE task_id=?1",
                rusqlite::params![&r.task_id],
            )?;
            task_id = r.task_id;
            lease_token = r.lease_token;
            Ok(())
        })
        .expect("create store");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_fo_test".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        let claim = handle_browser_claim(
            &state_dir,
            port,
            &json!({
                "task_id": task_id,
                "lease_token": lease_token,
                "claimant_id": "tab-fo-1"
            }),
        )
        .expect("claim browser task");
        assert_eq!(claim["ok"], true);

        // Insert a pending consultation to verify atomic expiry on failover
        let consult_id = store
            .transaction(|tx| {
                let (cid, _) = workcell::open_consultation(
                    tx,
                    &task_id,
                    &lease_token,
                    "maya",
                    "Need confirmation?",
                    &[],
                )?;
                Ok(cid)
            })
            .expect("request consultation");

        let fail_body = json!({
            "task_id": task_id,
            "lease_token": lease_token,
            "claimant_id": "tab-fo-1",
            "error": "Our systems have detected unusual traffic from your computer network (/sorry)"
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/fail HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{fail_body}",
                fail_body.len()
            ),
        );
        assert_eq!(st, 200, "POST /workcell/api/fail failover body: {body}");
        let val: Value = serde_json::from_str(&body).expect("failover json");
        assert_eq!(val["ok"], true);
        assert_eq!(val["status"], "failover_running");
        assert_eq!(val["failed_over"], true);
        assert_eq!(val["execution_surface"], "gemini_cli");
        assert_eq!(val["execution_transport"], "cli_acp_failover");
        assert!(
            val["failover_reason"]
                .as_str()
                .is_some_and(|r| r.contains("gemini_cli")),
            "expected failover_reason mentioning gemini_cli, got: {val}"
        );
        assert!(
            val["circuit_breaker_until_unix"].as_i64().unwrap_or(0) > crate::neural::now(),
            "safety signal must trip persistent circuit breaker before failover: {val}"
        );
        assert!(browser_circuit_breaker_state(&state_dir).is_some());
        assert!(active_browser_claim_owner(&state_dir, &task_id).is_none());

        let (db_surface, db_transport, db_reason): (Option<String>, Option<String>, Option<String>) =
            store
                .db
                .query_row(
                    "SELECT execution_surface, execution_transport, failover_reason
                     FROM delegated_tasks WHERE task_id = ?1",
                    rusqlite::params![&task_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .expect("query failover row");
        assert_eq!(db_surface.as_deref(), Some("gemini_cli"));
        assert_eq!(db_transport.as_deref(), Some("cli_acp_failover"));
        assert!(db_reason.as_deref().is_some_and(|r| r.contains("gemini_cli")));

        let consult_status: String = store
            .db
            .query_row(
                "SELECT status FROM delegated_consultations WHERE consultation_id = ?1",
                rusqlite::params![&consult_id],
                |r| r.get(0),
            )
            .expect("query consultation status");
        assert_eq!(consult_status, "expired");

        let _ = workcell::shutdown_active_workcells(Some(&mut store), &state_dir, "test cleanup");
        handle.shutdown();
    }

    #[test]
    fn detected_plan_heartbeat_ingestion_persists_without_clobbering_active_limits() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        let ws = tmp.path().join("ws_plan");
        std::fs::create_dir_all(&ws).expect("ws_plan");

        assert_eq!(
            normalize_detected_browser_plan("Gemini Ultra · 3.1 Pro"),
            Some("ultra")
        );
        assert_eq!(
            normalize_detected_browser_plan("Gemini Advanced"),
            Some("advanced")
        );
        assert_eq!(normalize_detected_browser_plan("Gemini 3.1 Pro"), Some("pro"));
        assert_eq!(normalize_detected_browser_plan("Google AI Pro"), Some("pro"));
        assert_eq!(normalize_detected_browser_plan("free"), Some("standard"));
        assert_eq!(normalize_detected_browser_plan("standard"), Some("standard"));
        assert_eq!(normalize_detected_browser_plan("Gemini 2.5 Flash"), None);
        assert_eq!(
            infer_browser_plan_from_model("Gemini Ultra · 3.1 Pro"),
            Some("ultra")
        );
        assert!(browser_plan_rank("ultra") > browser_plan_rank("pro"));
        assert!(browser_plan_rank("pro") > browser_plan_rank("standard"));
        assert_eq!(
            browser_plan_tier_from_detected("ultra"),
            Some(crate::fabric::BrowserPlanTier::Ultra)
        );
        assert_eq!(
            browser_plan_tier_from_detected("advanced"),
            Some(crate::fabric::BrowserPlanTier::Pro)
        );
        assert_eq!(
            browser_plan_tier_from_detected("standard"),
            Some(crate::fabric::BrowserPlanTier::Standard)
        );

        let reg = crate::fabric::FabricRegistry::open(&fabric_db).expect("open fabric");
        let limit_until = reg
            .record_surface_rate_limit("gemini_web_tasks", None, Some(600), "429 active limit")
            .expect("record active rate limit");
        assert!(limit_until > crate::fabric::now_unix_secs());

        // Model-inferred heartbeat detects "ultra" from "Gemini Ultra · 3.1 Pro" and persists without clobbering active limits.
        let hb_inferred = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-plan-1",
                "active_gemini_tabs": 1,
                "detected_model": "Gemini Ultra · 3.1 Pro"
            }),
        );
        assert_eq!(hb_inferred.detected_plan.as_deref(), Some("ultra"));
        let snap_ultra = reg
            .browser_budget_snapshot(crate::fabric::now_unix_secs())
            .expect("budget snapshot after ultra heartbeat");
        let snap_ultra_val = serde_json::to_value(&snap_ultra).expect("serialize snapshot");
        assert_eq!(snap_ultra_val["plan_tier"], "ultra");
        assert!(
            snap_ultra.next_allowed_unix.unwrap_or(0) >= limit_until,
            "persisting detected_plan must not clobber active rate limit: {snap_ultra:?}"
        );

        // Model-only heartbeat with lower-rank model ("Gemini 3.1 Pro" -> "pro") must NOT downgrade "ultra".
        let hb_no_downgrade = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-plan-1",
                "active_gemini_tabs": 1,
                "detected_model": "Gemini 3.1 Pro"
            }),
        );
        assert_eq!(
            hb_no_downgrade.detected_plan.as_deref(),
            Some("ultra"),
            "model-only heartbeat must not downgrade detected_plan"
        );
        let snap_still_ultra = reg
            .browser_budget_snapshot(crate::fabric::now_unix_secs())
            .expect("budget snapshot after model-only heartbeat");
        assert_eq!(
            serde_json::to_value(&snap_still_ultra).expect("serialize")["plan_tier"],
            "ultra"
        );

        // Keepalive heartbeat without detected_plan or detected_model must never overwrite Some with None.
        let hb_keepalive = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-plan-1",
                "active_gemini_tabs": 1
            }),
        );
        assert_eq!(hb_keepalive.detected_plan.as_deref(), Some("ultra"));

        // Explicit detected_plan always updates (e.g. account switched to Pro) while keeping active limits intact.
        let hb_explicit = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-plan-1",
                "active_gemini_tabs": 1,
                "detected_plan": "pro",
                "detected_model": "Gemini 3.1 Pro"
            }),
        );
        assert_eq!(hb_explicit.detected_plan.as_deref(), Some("pro"));
        let snap_pro = reg
            .browser_budget_snapshot(crate::fabric::now_unix_secs())
            .expect("budget snapshot after explicit pro heartbeat");
        assert_eq!(
            serde_json::to_value(&snap_pro).expect("serialize")["plan_tier"],
            "pro"
        );
        assert!(
            snap_pro.next_allowed_unix.unwrap_or(0) >= limit_until,
            "explicit detected_plan update must preserve active rate limit: {snap_pro:?}"
        );

        // Activity touch upgrades from pro -> ultra on Ultra model string and never downgrades on Pro.
        touch_browser_bridge_activity(&ws, Some("Gemini Ultra · 3.1 Pro"));
        assert_eq!(
            browser_bridge_status(&ws).detected_plan.as_deref(),
            Some("ultra")
        );
        touch_browser_bridge_activity(&ws, Some("Gemini 3.1 Pro"));
        assert_eq!(
            browser_bridge_status(&ws).detected_plan.as_deref(),
            Some("ultra")
        );
    }

    #[test]
    fn frontier_codename_plan_detection_standard_guard_and_claim_ingestion() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", &fabric_db);
        env.set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "0");

        // 1. Strict "gemini"-prefixed frontier codenames -> Ultra; bare codenames & generic labels -> None
        assert_eq!(
            normalize_detected_browser_plan("Gemini Carbon"),
            Some("ultra")
        );
        assert_eq!(
            infer_browser_plan_from_model("Gemini Carbon"),
            Some("ultra")
        );
        assert_eq!(
            browser_plan_tier_from_detected("Gemini Carbon"),
            Some(crate::fabric::BrowserPlanTier::Ultra)
        );
        assert_eq!(
            normalize_detected_browser_plan("Gemini Neon"),
            Some("ultra")
        );
        assert_eq!(
            browser_plan_tier_from_detected("Gemini Neon"),
            Some(crate::fabric::BrowserPlanTier::Ultra)
        );
        assert_eq!(
            normalize_detected_browser_plan("Gemini 4 Hydrogen"),
            Some("ultra")
        );
        assert_eq!(
            infer_browser_plan_from_model("Gemini 4 Hydrogen"),
            Some("ultra")
        );
        assert_eq!(
            browser_plan_tier_from_detected("Gemini 4 Hydrogen"),
            Some(crate::fabric::BrowserPlanTier::Ultra)
        );
        assert_eq!(
            normalize_detected_browser_plan("Gemini 4.0 Hydrogen"),
            Some("ultra")
        );

        assert_eq!(normalize_detected_browser_plan("Carbon"), None);
        assert_eq!(infer_browser_plan_from_model("Carbon"), None);
        assert_eq!(normalize_detected_browser_plan("NEON"), None);
        assert_eq!(normalize_detected_browser_plan("Hydrogen"), None);
        assert_eq!(normalize_detected_browser_plan("Gemini · Task"), None);
        assert_eq!(infer_browser_plan_from_model("Gemini · Task"), None);
        assert_eq!(normalize_detected_browser_plan("Gemini · Carbon"), None);

        // 2. Explicit "standard" (upsell CTA detected) is NEVER overridden by model inference
        let ws_std = tmp.path().join("ws_std_guard");
        std::fs::create_dir_all(&ws_std).expect("ws_std");
        let reg = crate::fabric::FabricRegistry::open(&fabric_db).expect("open fabric");

        let hb_std = update_browser_bridge_heartbeat(
            &ws_std,
            &json!({
                "bridge_id": "ext-std-1",
                "active_gemini_tabs": 1,
                "detected_plan": "standard",
                "detected_model": "Gemini Carbon"
            }),
        );
        assert_eq!(hb_std.detected_plan.as_deref(), Some("standard"));
        assert_eq!(hb_std.detected_model.as_deref(), Some("Gemini Carbon"));

        // Follow-up model-only heartbeat / activity touch must NOT upgrade explicit "standard" to "ultra"/"pro"
        let hb_model_only = update_browser_bridge_heartbeat(
            &ws_std,
            &json!({
                "bridge_id": "ext-std-1",
                "active_gemini_tabs": 1,
                "detected_model": "Gemini 4 Hydrogen"
            }),
        );
        assert_eq!(
            hb_model_only.detected_plan.as_deref(),
            Some("standard"),
            "model inference must never override explicit standard plan"
        );
        touch_browser_bridge_activity(&ws_std, Some("Gemini 3.1 Pro"));
        assert_eq!(
            browser_bridge_status(&ws_std).detected_plan.as_deref(),
            Some("standard")
        );
        let snap_std = reg
            .browser_budget_snapshot(crate::fabric::now_unix_secs())
            .expect("budget snapshot after standard guard");
        assert_eq!(
            serde_json::to_value(&snap_std).expect("serialize")["plan_tier"],
            "standard"
        );

        // Generic "Gemini · Task" must not clobber specific detected_model
        let hb_generic = update_browser_bridge_heartbeat(
            &ws_std,
            &json!({
                "bridge_id": "ext-std-1",
                "active_gemini_tabs": 1,
                "detected_model": "Gemini · Task"
            }),
        );
        assert_eq!(hb_generic.detected_model.as_deref(), Some("Gemini 3.1 Pro"));

        // 3. /workcell/api/claim ingests optional detected_plan & detected_model into sync_browser_detected_plan
        let ws_claim = tmp.path().join("ws_claim_plan");
        std::fs::create_dir_all(&ws_claim).expect("ws_claim");
        let mut claim_tid = String::new();
        let mut claim_lease = String::new();
        let _store = Store::create(&ws_claim, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_claim_plan" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_claim_plan', 'w_claim_plan', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let disp = workcell::dispatch_task(
                tx,
                "w_claim_plan",
                "maya",
                "inv_claim_plan",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Claim plan sync test".to_owned()),
                    brief: "Verify /claim detected_plan ingestion".to_owned(),
                    expected_output: Some("Done".to_owned()),
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            claim_tid = disp.task_id;
            claim_lease = disp.lease_token;
            Ok(())
        })
        .expect("create claim store");

        let claim_resp = handle_browser_claim(
            &ws_claim,
            18090,
            &json!({
                "task_id": claim_tid,
                "lease_token": claim_lease,
                "claimant_id": "ext-claim-1:tab:7",
                "model_id": "gemini-carbon",
                "model_name": "Gemini Carbon",
                "detected_model": "Gemini Carbon",
                "detected_plan": "ultra"
            }),
        )
        .expect("claim with detected_plan");
        assert_eq!(claim_resp["ok"], true);

        let claim_bridge = browser_bridge_status(&ws_claim);
        assert_eq!(claim_bridge.detected_plan.as_deref(), Some("ultra"));
        assert_eq!(claim_bridge.detected_model.as_deref(), Some("Gemini Carbon"));
        let snap_claim = reg
            .browser_budget_snapshot(crate::fabric::now_unix_secs())
            .expect("budget snapshot after claim");
        assert_eq!(
            serde_json::to_value(&snap_claim).expect("serialize")["plan_tier"],
            "ultra"
        );
    }

    #[test]
    fn authoritative_browser_budget_and_breaker_sync_across_status_heartbeat_cooldown() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        env.set("AI_PERSONAS_BROWSER_MAX_CONCURRENCY", "4");
        assert_eq!(browser_max_concurrency(), 1);

        let ws = tmp.path().join("ws_budget_sync");
        std::fs::create_dir_all(&ws).expect("ws_budget_sync");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: ws.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_budget_sync".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        let assert_full_budget_shape = |budget: &Value| {
            let obj = budget.as_object().expect("browser_budget must be object");
            for key in [
                "hourly_used",
                "hourly_cap",
                "daily_used",
                "daily_cap",
                "min_spacing_secs",
                "plan_tier",
                "preset",
                "effective_preset",
                "next_allowed_unix",
                "next_budget_slot_unix",
                "breaker_until_unix",
                "breaker_reason",
                "breaker_cleared_at_unix",
            ] {
                assert!(
                    obj.contains_key(key),
                    "browser_budget missing required key '{key}': {budget}"
                );
            }
        };

        // 1. Heartbeat ingests detected_plan and returns authoritative budget & policy fields
        let hb_req = json!({
            "bridge_id": "ext-sync-1",
            "active_gemini_tabs": 1,
            "detected_plan": "ultra",
            "detected_model": "Gemini Ultra · 3.1 Pro"
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{hb_req}",
                hb_req.len()
            ),
        );
        assert_eq!(st, 200, "heartbeat body: {body}");
        let hb_val: Value = serde_json::from_str(&body).expect("hb json");
        assert_eq!(hb_val["max_browser_concurrency"], 1);
        assert_eq!(hb_val["detected_plan"], "ultra");
        assert_eq!(hb_val["bridge"]["detected_plan"], "ultra");
        assert!(hb_val["routing_strategy"].is_string());
        assert!(hb_val["browser_budget_preset"].is_string());
        assert_full_budget_shape(&hb_val["browser_budget"]);
        assert_eq!(hb_val["browser_budget"]["plan_tier"], "ultra");

        // 2. Status matches heartbeat
        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200, "status body: {body}");
        let st_val: Value = serde_json::from_str(&body).expect("status json");
        assert_eq!(st_val["max_browser_concurrency"], 1);
        assert_eq!(st_val["detected_plan"], "ultra");
        assert_eq!(st_val["routing_strategy"], hb_val["routing_strategy"]);
        assert_eq!(
            st_val["browser_budget_preset"],
            hb_val["browser_budget_preset"]
        );
        assert_full_budget_shape(&st_val["browser_budget"]);
        assert_eq!(st_val["browser_budget"]["plan_tier"], "ultra");

        // 3. Cooldown trigger returns full budget, reason, circuit_breaker_reason, cleared_at, concurrency=1
        let cd_req = json!({
            "cooldown_secs": 300,
            "reason": "reCAPTCHA challenge"
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/cooldown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{cd_req}",
                cd_req.len()
            ),
        );
        assert_eq!(st, 200, "cooldown body: {body}");
        let cd_val: Value = serde_json::from_str(&body).expect("cd json");
        assert_eq!(cd_val["ok"], true);
        assert_eq!(cd_val["max_browser_concurrency"], 1);
        assert_eq!(cd_val["reason"], "reCAPTCHA challenge");
        assert_eq!(cd_val["circuit_breaker_reason"], "reCAPTCHA challenge");
        assert!(cd_val
            .as_object()
            .expect("cd object")
            .contains_key("circuit_breaker_cleared_at_unix"));
        assert_full_budget_shape(&cd_val["browser_budget"]);
        let cb_until = cd_val["circuit_breaker_until_unix"].as_i64().unwrap_or(0);
        assert!(cb_until > crate::neural::now());
        assert_eq!(
            cd_val["browser_budget"]["breaker_until_unix"].as_i64(),
            Some(cb_until)
        );

        // 4. Subsequent heartbeat and status both agree 100% on breaker & budget
        let hb_keep = json!({ "bridge_id": "ext-sync-1", "active_gemini_tabs": 1 }).to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{hb_keep}",
                hb_keep.len()
            ),
        );
        assert_eq!(st, 200);
        let hb_cb: Value = serde_json::from_str(&body).expect("hb_cb json");
        assert_eq!(hb_cb["circuit_breaker_until_unix"], cb_until);
        assert_eq!(hb_cb["bridge"]["circuit_breaker_until_unix"], cb_until);
        assert_eq!(
            hb_cb["browser_budget"]["breaker_until_unix"].as_i64(),
            Some(cb_until)
        );
        assert_eq!(hb_cb["circuit_breaker_reason"], "reCAPTCHA challenge");
        assert_eq!(hb_cb["max_browser_concurrency"], 1);

        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let st_cb: Value = serde_json::from_str(&body).expect("st_cb json");
        assert_eq!(st_cb["circuit_breaker_until_unix"], cb_until);
        assert_eq!(st_cb["bridge"]["circuit_breaker_until_unix"], cb_until);
        assert_eq!(
            st_cb["browser_budget"]["breaker_until_unix"].as_i64(),
            Some(cb_until)
        );

        // 5. Cooldown clear returns full budget, cleared_at, concurrency=1, and syncs across heartbeat & status
        let clr_req = json!({ "clear": true }).to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/cooldown HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{clr_req}",
                clr_req.len()
            ),
        );
        assert_eq!(st, 200, "clear body: {body}");
        let clr_val: Value = serde_json::from_str(&body).expect("clr json");
        assert_eq!(clr_val["ok"], true);
        assert_eq!(clr_val["circuit_breaker_until_unix"], 0);
        assert!(clr_val["circuit_breaker_reason"].is_null());
        let cleared_at = clr_val["circuit_breaker_cleared_at_unix"]
            .as_i64()
            .unwrap_or(0);
        assert!(cleared_at > 0);
        assert_eq!(clr_val["max_browser_concurrency"], 1);
        assert_full_budget_shape(&clr_val["browser_budget"]);
        assert!(clr_val["browser_budget"]["breaker_until_unix"].is_null());
        assert_eq!(
            clr_val["browser_budget"]["breaker_cleared_at_unix"].as_i64(),
            Some(cleared_at)
        );

        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{hb_keep}",
                hb_keep.len()
            ),
        );
        assert_eq!(st, 200);
        let hb_clr: Value = serde_json::from_str(&body).expect("hb_clr json");
        assert_eq!(hb_clr["circuit_breaker_until_unix"], 0);
        assert_eq!(hb_clr["bridge"]["circuit_breaker_until_unix"], 0);
        assert_eq!(hb_clr["circuit_breaker_cleared_at_unix"], cleared_at);
        assert_eq!(hb_clr["bridge"]["circuit_breaker_cleared_at_unix"], cleared_at);
        assert!(hb_clr["browser_budget"]["breaker_until_unix"].is_null());
        assert_eq!(
            hb_clr["browser_budget"]["breaker_cleared_at_unix"].as_i64(),
            Some(cleared_at)
        );

        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200);
        let st_clr: Value = serde_json::from_str(&body).expect("st_clr json");
        assert_eq!(st_clr["circuit_breaker_until_unix"], 0);
        assert_eq!(st_clr["bridge"]["circuit_breaker_until_unix"], 0);
        assert_eq!(st_clr["circuit_breaker_cleared_at_unix"], cleared_at);
        assert_eq!(st_clr["bridge"]["circuit_breaker_cleared_at_unix"], cleared_at);
        assert!(st_clr["browser_budget"]["breaker_until_unix"].is_null());

        handle.shutdown();
    }

    #[test]
    fn spilled_over_browser_task_full_lifecycle_preserves_execution_surface() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        env.set("AI_PERSONAS_BROWSER_COOLDOWN_SECS", "0");

        assert_eq!(
            resolve_chrome_extension_browser_target(
                "antigravity",
                Some("gemini_web_tasks"),
                Some("chrome_extension"),
            ),
            Some(("gemini_web_tasks", web_handoff::SurfaceTarget::GeminiTasks))
        );
        assert_eq!(
            resolve_chrome_extension_browser_target(
                "auto",
                Some("gemini_web_notebook"),
                Some("chrome_extension"),
            ),
            Some((
                "gemini_web_notebook",
                web_handoff::SurfaceTarget::GeminiNotebook
            ))
        );
        for non_ext in [
            "cli_acp_failover",
            "stdio_acp",
            "claude_headless",
            "codex_app_server",
            "chrome_cdp",
        ] {
            assert!(
                resolve_chrome_extension_browser_target(
                    "antigravity",
                    Some("gemini_web_tasks"),
                    Some(non_ext),
                )
                .is_none(),
                "transport '{non_ext}' must be rejected for chrome_extension browser targets"
            );
        }
        assert!(resolve_chrome_extension_browser_target("antigravity", None, None).is_none());

        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut tid_spill = String::new();
        let mut lease_spill = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_spill" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_spill', 'w_spill', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let r_spill = workcell::dispatch_task(
                tx,
                "w_spill",
                "maya",
                "inv_spill",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "antigravity".to_owned(),
                    title: Some("Spilled-over browser task".to_owned()),
                    brief: "Execute spilled-over task via Gemini Chrome extension".to_owned(),
                    expected_output: Some("Grounded result".to_owned()),
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            let r_cli = workcell::dispatch_task(
                tx,
                "w_spill",
                "alex",
                "inv_spill",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "antigravity".to_owned(),
                    title: Some("Normal CLI task".to_owned()),
                    brief: "Runs on stdio_acp, not browser".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: None,
                    model: None,
                    parent_task_id: None,
                },
            )?;
            tx.execute(
                "UPDATE delegated_tasks
                 SET status='queued',
                     execution_surface='gemini_web_tasks',
                     execution_transport='chrome_extension'
                 WHERE task_id=?1",
                rusqlite::params![&r_spill.task_id],
            )?;
            tx.execute(
                "UPDATE delegated_tasks
                 SET status='running',
                     execution_surface='antigravity',
                     execution_transport='stdio_acp'
                 WHERE task_id=?1",
                rusqlite::params![&r_cli.task_id],
            )?;
            tid_spill = r_spill.task_id;
            lease_spill = r_spill.lease_token;
            Ok(())
        })
        .expect("create store");

        // 1. count_active_browser_tasks sees the spilled-over queued task and ignores stdio_acp
        assert_eq!(count_active_browser_tasks(&state_dir), (1, 0));

        // 2. collect_pending_browser_tasks surfaces it with browser surface + requested_surface
        let pending = collect_pending_browser_tasks(&state_dir).expect("collect pending");
        assert_eq!(pending.len(), 1, "expected 1 pending spilled-over task: {pending:?}");
        assert_eq!(pending[0]["task_id"], tid_spill);
        assert_eq!(pending[0]["surface"], "gemini_web_tasks");
        assert_eq!(pending[0]["requested_surface"], "antigravity");
        assert_eq!(pending[0]["execution_surface"], "gemini_web_tasks");
        assert_eq!(pending[0]["execution_transport"], "chrome_extension");
        assert!(pending[0]["acp_bootstrap_prompt"]
            .as_str()
            .unwrap_or("")
            .contains("surface: gemini_web_tasks"));

        // 3. handle_browser_claim preserves execution_surface='gemini_web_tasks' (never clobbers back to 'antigravity')
        let claim = handle_browser_claim(
            &state_dir,
            18090,
            &json!({
                "task_id": tid_spill,
                "lease_token": lease_spill,
                "claimant_id": "tab-spill-1",
                "model_id": "gemini-3.1-pro",
                "model_name": "Gemini 3.1 Pro"
            }),
        )
        .expect("claim spilled-over task");
        assert_eq!(claim["ok"], true);
        assert_eq!(claim["surface"], "gemini_web_tasks");
        assert_eq!(claim["requested_surface"], "antigravity");
        assert_eq!(claim["execution_surface"], "gemini_web_tasks");
        assert_eq!(claim["execution_transport"], "chrome_extension");
        assert!(claim["acp_bootstrap_prompt"]
            .as_str()
            .unwrap_or("")
            .contains("surface: gemini_web_tasks"));

        let st_check = Store::open(&state_dir).expect("open store");
        let (db_req_surface, db_exec_surface, db_transport, db_status): (
            String,
            Option<String>,
            Option<String>,
            String,
        ) = st_check
            .db
            .query_row(
                "SELECT surface, execution_surface, execution_transport, status
                 FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![&tid_spill],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("query spilled row after claim");
        assert_eq!(db_req_surface, "antigravity");
        assert_eq!(db_exec_surface.as_deref(), Some("gemini_web_tasks"));
        assert_eq!(db_transport.as_deref(), Some("chrome_extension"));
        assert_eq!(db_status, "running");

        assert_eq!(count_active_browser_tasks(&state_dir), (0, 1));
        assert!(
            collect_pending_browser_tasks(&state_dir)
                .expect("collect while spilled running")
                .is_empty(),
            "running spilled-over task must occupy the single browser concurrency slot"
        );

        let live_after_claim = crate::neural::live::read_workcell(&state_dir, &tid_spill)
            .expect("live workcell after claim");
        assert_eq!(
            live_after_claim.workcell_execution_surface.as_deref(),
            Some("gemini_web_tasks")
        );
        assert_eq!(
            live_after_claim.workcell_execution_transport.as_deref(),
            Some("chrome_extension")
        );

        // 4. handle_browser_stream prefers execution_surface over requested surface
        let stream = handle_browser_stream(
            &state_dir,
            &json!({
                "task_id": tid_spill,
                "lease_token": lease_spill,
                "delta": "Streaming spilled-over browser workcell output...",
                "is_thought": false
            }),
        )
        .expect("stream spilled-over task");
        assert_eq!(stream["ok"], true);
        let live_after_stream = crate::neural::live::read_workcell(&state_dir, &tid_spill)
            .expect("live workcell after stream");
        assert_eq!(
            live_after_stream.workcell_execution_surface.as_deref(),
            Some("gemini_web_tasks"),
            "expected live workcell execution_surface to remain gemini_web_tasks"
        );
        let live_json = serde_json::to_value(&live_after_stream).expect("serialize live progress");
        assert!(
            live_json["invocation"]
                .as_str()
                .is_some_and(|inv| inv.contains("gemini_web_tasks")),
            "expected live invocation to prefer execution_surface: {:?}",
            live_json["invocation"]
        );
        assert!(live_after_stream
            .live_preview
            .as_deref()
            .unwrap_or("")
            .contains("Streaming spilled-over browser workcell output"));

        // 4b. handle_workcell_state prefers execution_surface
        let state_snap = handle_workcell_state(&state_dir).expect("workcell state");
        let spilled_entry = state_snap["tasks"]
            .as_array()
            .expect("tasks array")
            .iter()
            .find(|t| t["task_id"] == tid_spill)
            .expect("spilled task in state");
        assert_eq!(spilled_entry["execution_surface"], "gemini_web_tasks");
        assert!(spilled_entry["atomic_prompt"]
            .as_str()
            .is_some_and(|p| p.contains(&tid_spill)));

        // 5. Completion transitions cleanly and clears active browser counts & live stream
        let completed = handle_complete_task_tool(
            &state_dir,
            &lease_spill,
            false,
            &json!({
                "task_id": tid_spill,
                "summary": "Spilled-over browser task completed cleanly",
                "artifacts": []
            }),
        )
        .expect("complete spilled-over task");
        assert_eq!(completed["status"], "completed");
        assert_eq!(count_active_browser_tasks(&state_dir), (0, 0));
        assert!(crate::neural::live::read_workcell(&state_dir, &tid_spill).is_none());

        let (done_status, done_exec_surface): (String, Option<String>) = st_check
            .db
            .query_row(
                "SELECT status, execution_surface FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![&tid_spill],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("query spilled row after completion");
        assert_eq!(done_status, "completed");
        assert_eq!(done_exec_surface.as_deref(), Some("gemini_web_tasks"));
    }

    fn spawn_mock_bridge_http_server(
        healthz_body: String,
        bridge_status_body: String,
    ) -> (u16, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock listener");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking mock listener");
        let port = listener.local_addr().expect("mock local_addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req.lines().next().unwrap_or("");
                        let path = first_line.split_whitespace().nth(1).unwrap_or("");
                        let (status_line, body) = if path == "/healthz" {
                            ("HTTP/1.1 200 OK", healthz_body.as_str())
                        } else if path == "/workcell/api/bridge/status" {
                            ("HTTP/1.1 200 OK", bridge_status_body.as_str())
                        } else {
                            ("HTTP/1.1 404 Not Found", r#"{"ok":false}"#)
                        };
                        let resp = format!(
                            "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop, handle)
    }

    #[test]
    fn expected_browser_extension_version_matches_manifest_json() {
        let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("extensions/gemini-acp-bridge/manifest.json");
        let raw = std::fs::read_to_string(&manifest_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", manifest_path.display()));
        let val: Value = serde_json::from_str(&raw).expect("manifest.json must be valid JSON");
        let manifest_ver = val
            .get("version")
            .and_then(Value::as_str)
            .expect("manifest.json missing string version");
        assert_eq!(
            manifest_ver, EXPECTED_BROWSER_EXTENSION_VERSION,
            "EXPECTED_BROWSER_EXTENSION_VERSION must match extensions/gemini-acp-bridge/manifest.json"
        );
    }

    #[test]
    fn extension_semver_comparison_and_outdated_matrix() {
        use std::cmp::Ordering as CmpOrd;

        // Equal cases (leading v/V, ignored +build, Chrome MV3 1-4 segment zero-padding).
        for (a, b) in [
            ("0.2.5", "0.2.5"),
            ("v0.2.5", "0.2.5"),
            ("V0.2.5+build.42", "0.2.5+other.9"),
            ("0.2.5.0", "0.2.5"),
            ("1", "1.0.0.0"),
            ("0.2.5-rc.1+sha.abc", "0.2.5-rc.1+sha.def"),
        ] {
            assert_eq!(
                compare_extension_versions(a, b),
                Some(CmpOrd::Equal),
                "expected {a} == {b}"
            );
        }

        // Strict ordering cases including numeric minor/patch (0.10.0 > 0.2.5) and 4-segment MV3.
        for (older, newer) in [
            ("0.2.2", "0.2.5"),
            ("0.2.4", "0.2.5"),
            ("0.2", "0.2.5"),
            ("0.2.5", "0.2.5.1"),
            ("0.2.5", "0.10.0"),
            ("0.2.5", "1.0.0"),
            ("0.2.5-alpha", "0.2.5-alpha.1"),
            ("0.2.5-alpha.1", "0.2.5-alpha.beta"),
            ("0.2.5-alpha.beta", "0.2.5-beta"),
            ("0.2.5-beta", "0.2.5-beta.2"),
            ("0.2.5-beta.2", "0.2.5-beta.11"),
            ("0.2.5-beta.11", "0.2.5-rc.1"),
            ("0.2.5-rc.1", "0.2.5"),
        ] {
            assert_eq!(
                compare_extension_versions(older, newer),
                Some(CmpOrd::Less),
                "expected {older} < {newer}"
            );
            assert_eq!(
                compare_extension_versions(newer, older),
                Some(CmpOrd::Greater),
                "expected {newer} > {older}"
            );
        }

        // Empty / malformed versions must return None.
        for bad in [
            "",
            "   ",
            "v",
            "dev",
            "unknown",
            "0.2.5.1.2",
            "0..2",
            ".1.2",
            "1.2.",
            "0.2.5-",
            "0.2.5+",
            "vv0.2.5",
            "0.2.5-alpha..1",
            "0.2.5+meta..1",
            "0.02.5",
            "0.2.5-01",
            "0.2.5 bad",
        ] {
            assert_eq!(
                compare_extension_versions(bad, "0.2.5"),
                None,
                "expected malformed '{bad}' to return None"
            );
            assert!(
                !is_extension_version_outdated(Some(bad), "0.2.5"),
                "malformed '{bad}' must fail closed (false)"
            );
        }

        // Outdated matrix (fail-closed on None/equal/newer; true strictly when older).
        assert!(!is_extension_version_outdated(None, "0.2.5"));
        assert!(!is_extension_version_outdated(Some("0.2.5"), "0.2.5"));
        assert!(!is_extension_version_outdated(Some("v0.2.5+build.1"), "0.2.5"));
        assert!(!is_extension_version_outdated(Some("0.2.6"), "0.2.5"));
        assert!(!is_extension_version_outdated(Some("0.10.0"), "0.2.5"));
        assert!(is_extension_version_outdated(Some("0.2.4"), "0.2.5"));
        assert!(is_extension_version_outdated(Some("0.2.2"), "0.2.5"));
        assert!(is_extension_version_outdated(Some("v0.2.0"), "0.2.5"));
        assert!(is_extension_version_outdated(Some("0.2.5-rc.1"), "0.2.5"));

        // BrowserBridgeStatus::is_extension_outdated requires connected == true and never serializes to disk.
        let disconnected_old = BrowserBridgeStatus {
            connected: false,
            extension_version: Some("0.2.2".to_owned()),
            ..BrowserBridgeStatus::default()
        };
        assert!(!disconnected_old.is_extension_outdated());

        let connected_old = BrowserBridgeStatus {
            connected: true,
            extension_version: Some("0.2.2".to_owned()),
            ..BrowserBridgeStatus::default()
        };
        assert!(connected_old.is_extension_outdated());
        let serialized = serde_json::to_value(&connected_old).expect("serialize status");
        assert!(
            serialized.get("extension_outdated").is_none(),
            "extension_outdated must be computed dynamically and not persisted to disk"
        );

        let connected_current = BrowserBridgeStatus {
            connected: true,
            extension_version: Some(EXPECTED_BROWSER_EXTENSION_VERSION.to_owned()),
            ..BrowserBridgeStatus::default()
        };
        assert!(!connected_current.is_extension_outdated());
    }

    #[test]
    fn bridge_status_and_heartbeat_report_expected_version_and_outdated_flag() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        let ws = tmp.path().join("ws_ext_ver");
        std::fs::create_dir_all(&ws).expect("ws_ext_ver");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: ws.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_ext_ver".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        // 1. Disconnected status reports expected_extension_version and extension_outdated=false.
        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200, "status body: {body}");
        let v0: Value = serde_json::from_str(&body).expect("status json");
        assert_eq!(
            v0["expected_extension_version"],
            EXPECTED_BROWSER_EXTENSION_VERSION
        );
        assert_eq!(v0["extension_outdated"], false);

        // 2. Heartbeat with outdated version 0.2.2 sets extension_outdated=true in both endpoints.
        let hb_old = json!({
            "bridge_id": "ext-ver-1",
            "browser": "Chrome",
            "extension_version": "0.2.2",
            "active_gemini_tabs": 1
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{hb_old}",
                hb_old.len()
            ),
        );
        assert_eq!(st, 200, "hb_old body: {body}");
        let hb_old_val: Value = serde_json::from_str(&body).expect("hb_old json");
        assert_eq!(
            hb_old_val["expected_extension_version"],
            EXPECTED_BROWSER_EXTENSION_VERSION
        );
        assert_eq!(hb_old_val["extension_outdated"], true);
        assert_eq!(hb_old_val["bridge"]["extension_version"], "0.2.2");

        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200, "status old body: {body}");
        let st_old_val: Value = serde_json::from_str(&body).expect("st_old json");
        assert_eq!(
            st_old_val["expected_extension_version"],
            EXPECTED_BROWSER_EXTENSION_VERSION
        );
        assert_eq!(st_old_val["extension_outdated"], true);

        // Persisted disk file must not contain extension_outdated.
        let disk_raw = std::fs::read_to_string(
            canonical_workspace_key(&ws)
                .join(".agents")
                .join("browser_bridge_status.json"),
        )
        .expect("read persisted status");
        assert!(
            !disk_raw.contains("extension_outdated"),
            "persisted browser_bridge_status.json must not include extension_outdated"
        );

        // 3. Heartbeat upgraded to EXPECTED_BROWSER_EXTENSION_VERSION clears extension_outdated.
        let hb_cur = json!({
            "bridge_id": "ext-ver-1",
            "browser": "Chrome",
            "extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
            "active_gemini_tabs": 1
        })
        .to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{hb_cur}",
                hb_cur.len()
            ),
        );
        assert_eq!(st, 200, "hb_cur body: {body}");
        let hb_cur_val: Value = serde_json::from_str(&body).expect("hb_cur json");
        assert_eq!(
            hb_cur_val["expected_extension_version"],
            EXPECTED_BROWSER_EXTENSION_VERSION
        );
        assert_eq!(hb_cur_val["extension_outdated"], false);

        let (st, _, body) = raw_http_request(
            port,
            &format!("GET /workcell/api/bridge/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert_eq!(st, 200, "status cur body: {body}");
        let st_cur_val: Value = serde_json::from_str(&body).expect("st_cur json");
        assert_eq!(st_cur_val["extension_outdated"], false);

        handle.shutdown();
        let ws_key = canonical_workspace_key(&ws);
        if let Some(map) = BROWSER_BRIDGE_STATES.get() {
            if let Ok(mut guard) = map.lock() {
                guard.remove(&ws_key);
            }
        }
    }

    #[test]
    fn probe_browser_bridge_status_on_ports_finds_live_gateway_and_disk_fallback() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        if let Some(map) = BROWSER_BRIDGE_STATES.get() {
            if let Ok(mut guard) = map.lock() {
                guard.clear();
            }
        }

        let now_s = crate::neural::now();

        // 1. Disk fallback when no ports are scanned.
        let ws_disk = tmp.path().join("ws_probe_disk");
        std::fs::create_dir_all(&ws_disk).expect("ws_probe_disk");
        let disk_status = BrowserBridgeStatus {
            connected: true,
            bridge_id: Some("disk-fallback-bridge".to_owned()),
            browser: Some("Chrome".to_owned()),
            extension_version: Some(EXPECTED_BROWSER_EXTENSION_VERSION.to_owned()),
            active_gemini_tabs: 1,
            last_heartbeat_unix: now_s,
            ..BrowserBridgeStatus::default()
        };
        persist_browser_bridge_status(&canonical_workspace_key(&ws_disk), &disk_status);

        let from_disk = probe_browser_bridge_status_on_ports(Some(&ws_disk), &[])
            .expect("should find connected disk fallback");
        assert!(from_disk.connected);
        assert_eq!(
            from_disk.bridge_id.as_deref(),
            Some("disk-fallback-bridge")
        );
        assert!(!from_disk.is_extension_outdated());

        // 2. Live loopback port scanner finds connected gateway and prefers outdated extension.
        let current_body = json!({
            "ok": true,
            "bridge": {
                "connected": true,
                "bridge_id": "live-gw-current",
                "browser": "Chrome",
                "extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
                "active_gemini_tabs": 1,
                "last_heartbeat_unix": now_s,
                "active_sessions": []
            }
        })
        .to_string();
        let outdated_body = json!({
            "ok": true,
            "bridge": {
                "connected": true,
                "bridge_id": "live-gw-outdated",
                "browser": "Chrome",
                "extension_version": "0.2.2",
                "active_gemini_tabs": 1,
                "last_heartbeat_unix": now_s - 5,
                "active_sessions": []
            }
        })
        .to_string();

        let (port_cur, stop_cur, join_cur) =
            spawn_mock_bridge_http_server(r#"{"ok":true}"#.to_owned(), current_body);
        let (port_old, stop_old, join_old) =
            spawn_mock_bridge_http_server(r#"{"ok":true}"#.to_owned(), outdated_body);

        let found_cur = probe_browser_bridge_status_on_ports(None, &[port_cur])
            .expect("should find live current gateway on port_cur");
        assert_eq!(found_cur.bridge_id.as_deref(), Some("live-gw-current"));
        assert!(!found_cur.is_extension_outdated());

        let found_best = probe_browser_bridge_status_on_ports(None, &[port_cur, port_old])
            .expect("should find live gateways on port_cur + port_old");
        assert_eq!(
            found_best.bridge_id.as_deref(),
            Some("live-gw-outdated"),
            "probe must prefer outdated connected extension so operator gets warning"
        );
        assert!(found_best.is_extension_outdated());

        stop_cur.store(true, Ordering::Relaxed);
        stop_old.store(true, Ordering::Relaxed);
        join_cur.join().expect("join mock cur");
        join_old.join().expect("join mock old");
    }

    #[test]
    fn update_browser_bridge_heartbeat_repersists_every_10s_under_4s_keepalives() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        let ws = tmp.path().join("ws_hb_10s");
        std::fs::create_dir_all(&ws).expect("ws_hb_10s");
        let key = canonical_workspace_key(&ws);

        let payload = json!({
            "bridge_id": "ext-keepalive-4s",
            "browser": "Chrome",
            "extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
            "active_gemini_tabs": 1
        });
        let first = update_browser_bridge_heartbeat(&ws, &payload);
        assert!(first.connected);

        let now_s = crate::neural::now();

        // Simulate 4s keepalives where last disk persist was 12s ago and previous heartbeat was 4s ago.
        // Before the fix, `last_persisted_unix.max(prev_heartbeat_unix)` evaluated to `now_s - 4`,
        // preventing disk re-persistence forever under identical 4s heartbeats.
        {
            let map = BROWSER_BRIDGE_STATES.get().expect("bridge map initialized");
            let mut guard = map.lock().expect("lock bridge map");
            let rt = guard.get_mut(&key).expect("rt entry present");
            rt.last_persisted_unix = now_s - 12;
            rt.status.last_heartbeat_unix = now_s - 4;
            let mut stale_disk = rt.status.clone();
            stale_disk.last_heartbeat_unix = now_s - 12;
            persist_browser_bridge_status(&key, &stale_disk);
        }

        let after_12s = update_browser_bridge_heartbeat(&ws, &payload);
        assert!(after_12s.connected);
        let persisted_after_12s = read_persisted_browser_bridge_status(&key)
            .expect("disk status must exist after 12s keepalive");
        assert!(
            persisted_after_12s.last_heartbeat_unix >= now_s,
            "expected disk status to re-persist once >=10s elapsed since last_persisted_unix (got {}, now={})",
            persisted_after_12s.last_heartbeat_unix,
            now_s
        );

        // Verify throttle still suppresses writes when <10s have elapsed since last_persisted_unix.
        {
            let map = BROWSER_BRIDGE_STATES.get().expect("bridge map initialized");
            let mut guard = map.lock().expect("lock bridge map");
            let rt = guard.get_mut(&key).expect("rt entry present");
            rt.last_persisted_unix = now_s - 4;
            rt.status.last_heartbeat_unix = now_s - 4;
            let mut recent_disk = rt.status.clone();
            recent_disk.last_heartbeat_unix = now_s - 4;
            persist_browser_bridge_status(&key, &recent_disk);
        }

        let _ = update_browser_bridge_heartbeat(&ws, &payload);
        let persisted_after_4s =
            read_persisted_browser_bridge_status(&key).expect("disk status after 4s");
        assert_eq!(
            persisted_after_4s.last_heartbeat_unix,
            now_s - 4,
            "identical keepalive <10s since last persist must remain throttled"
        );

        if let Some(map) = BROWSER_BRIDGE_STATES.get() {
            if let Ok(mut guard) = map.lock() {
                guard.remove(&key);
            }
        }
    }

    #[test]
    fn browser_bridge_status_live_probes_loopback_gateway_when_disk_stale() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        let ws = tmp.path().join("ws_live_probe");
        std::fs::create_dir_all(&ws).expect("ws_live_probe");
        let key = canonical_workspace_key(&ws);
        if let Some(map) = BROWSER_BRIDGE_STATES.get() {
            if let Ok(mut guard) = map.lock() {
                guard.remove(&key);
            }
        }

        let now_s = crate::neural::now();
        let stale_disk = BrowserBridgeStatus {
            connected: true,
            bridge_id: Some("stale-disk-bridge".to_owned()),
            browser: Some("Chrome".to_owned()),
            extension_version: Some("0.2.2".to_owned()),
            active_gemini_tabs: 1,
            last_heartbeat_unix: now_s - 300,
            ..BrowserBridgeStatus::default()
        };
        persist_browser_bridge_status(&key, &stale_disk);

        // Local disk-only check sees stale timestamp and reports disconnected.
        assert!(!browser_bridge_status(&ws).connected);

        let healthz_body = json!({
            "ok": true,
            "workspace_root": key.to_string_lossy(),
        })
        .to_string();
        let bridge_body = json!({
            "ok": true,
            "bridge": {
                "connected": true,
                "bridge_id": "cross-proc-live-bridge",
                "browser": "Chrome",
                "extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
                "active_gemini_tabs": 2,
                "detected_plan": "ultra",
                "last_heartbeat_unix": now_s,
                "active_sessions": []
            }
        })
        .to_string();
        let (mock_port, stop_srv, join_srv) =
            spawn_mock_bridge_http_server(healthz_body, bridge_body);

        // Advertise the mock gateway port in `.agents/mcp_gateway.json` for discovery.
        std::fs::create_dir_all(key.join(".agents")).expect("create .agents");
        std::fs::write(
            key.join(".agents").join("mcp_gateway.json"),
            json!({ "port": mock_port }).to_string(),
        )
        .expect("write mcp_gateway.json");

        let live = browser_bridge_status_live(&ws);
        assert!(
            live.connected,
            "browser_bridge_status_live must probe loopback gateway when disk status is stale"
        );
        assert_eq!(live.bridge_id.as_deref(), Some("cross-proc-live-bridge"));
        assert_eq!(
            live.extension_version.as_deref(),
            Some(EXPECTED_BROWSER_EXTENSION_VERSION)
        );
        assert_eq!(live.active_gemini_tabs, 2);

        stop_srv.store(true, Ordering::Relaxed);
        join_srv.join().expect("join mock live server");

        // After the remote gateway stops, browser_bridge_status_live falls back cleanly to local.
        let fallback = browser_bridge_status_live(&ws);
        assert!(!fallback.connected);
    }

    #[test]
    fn browser_fail_preserves_partial_output_in_result_digest() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        let state_dir = tmp.path().join("state_partial_fail");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut tid_with = String::new();
        let mut lease_with = String::new();
        let mut tid_without = String::new();
        let mut lease_without = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_partial_fail" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_pf', 'w_partial_fail', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let r1 = workcell::dispatch_task(
                tx,
                "w_partial_fail",
                "maya",
                "inv_pf",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Task with partial output".to_owned()),
                    brief: "Generate architectural review".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            let r2 = workcell::dispatch_task(
                tx,
                "w_partial_fail",
                "alex",
                "inv_pf",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Task without partial output".to_owned()),
                    brief: "Generate summary".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            tid_with = r1.task_id;
            lease_with = r1.lease_token;
            tid_without = r2.task_id;
            lease_without = r2.lease_token;
            Ok(())
        })
        .expect("create store");

        let partial_text = "Section 1 findings: heartbeat throttle skipped disk persistence";
        let resp_with = handle_browser_fail(
            &state_dir,
            None,
            &json!({
                "task_id": tid_with,
                "lease_token": lease_with,
                "no_failover": true,
                "error": "Gemini tab interrupted after partial stream",
                "partial_output": partial_text,
            }),
        )
        .expect("handle_browser_fail with partial_output");
        assert_eq!(resp_with["ok"], true);
        assert_eq!(resp_with["status"], "failed");
        assert_eq!(resp_with["failed_over"], false);
        let digest_with = resp_with["receipt"]["result_digest"]
            .as_str()
            .expect("result_digest for failed task");

        let resp_without = handle_browser_fail(
            &state_dir,
            None,
            &json!({
                "task_id": tid_without,
                "lease_token": lease_without,
                "no_failover": true,
                "error": "Gemini tab crashed before output",
                "partial_output": "   ",
            }),
        )
        .expect("handle_browser_fail without partial_output");
        assert_eq!(resp_without["ok"], true);
        let digest_without = resp_without["receipt"]["result_digest"]
            .as_str()
            .expect("result_digest without partial");

        let st_check = Store::open(&state_dir).expect("open store");
        let bytes_with: Vec<u8> = st_check
            .db
            .query_row(
                "SELECT bytes FROM objects WHERE digest = ?1",
                rusqlite::params![digest_with],
                |r| r.get(0),
            )
            .expect("read result_digest object with partial_output");
        let payload_with: Value = serde_json::from_slice(&bytes_with).expect("parse result json");
        assert_eq!(payload_with["status"], "failed");
        assert_eq!(
            payload_with["summary"],
            "Gemini tab interrupted after partial stream"
        );
        assert_eq!(payload_with["partial_output"], partial_text);

        let bytes_without: Vec<u8> = st_check
            .db
            .query_row(
                "SELECT bytes FROM objects WHERE digest = ?1",
                rusqlite::params![digest_without],
                |r| r.get(0),
            )
            .expect("read result_digest object without partial_output");
        let payload_without: Value =
            serde_json::from_slice(&bytes_without).expect("parse result json without partial");
        assert_eq!(payload_without["status"], "failed");
        assert!(
            payload_without.get("partial_output").is_none(),
            "empty/whitespace partial_output must be omitted from result_payload"
        );
    }

    #[test]
    fn handle_browser_claim_rejects_with_429_while_circuit_breaker_is_open() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let fabric_db = tmp.path().join("fabric.sqlite");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", &fabric_db);

        // Verify 6h ToS floor on default_browser_circuit_breaker_secs() and unusual-traffic helper,
        // while preserving 60s minimum for non-unusual-traffic operator cooldowns.
        env.set("AI_PERSONAS_BROWSER_CIRCUIT_BREAKER_SECS", "60");
        assert_eq!(
            default_browser_circuit_breaker_secs(),
            crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS
        );
        env.remove("AI_PERSONAS_BROWSER_CIRCUIT_BREAKER_SECS");
        assert_eq!(
            default_browser_circuit_breaker_secs(),
            crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS
        );
        assert_eq!(
            browser_circuit_breaker_min_secs("Google unusual traffic detected"),
            crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS
        );
        assert_eq!(browser_circuit_breaker_min_secs("operator maintenance pause"), 60);

        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut task_id = String::new();
        let mut lease_token = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_claim_cb" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_claim_cb', 'w_claim_cb', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let disp = workcell::dispatch_task(
                tx,
                "w_claim_cb",
                "maya",
                "inv_claim_cb",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Browser claim breaker guard test".to_owned()),
                    brief: "Verify POST /workcell/api/claim rejects while breaker is open"
                        .to_owned(),
                    expected_output: Some("Done".to_owned()),
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            task_id = disp.task_id;
            lease_token = disp.lease_token;
            Ok(())
        })
        .expect("create store");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir.clone(),
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_claim_cb_test".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        // 1. Trip unusual-traffic circuit breaker (60s requested -> clamped to 6h floor)
        let now_before = crate::neural::now();
        let until = trigger_browser_circuit_breaker(
            &state_dir,
            60,
            "Google unusual traffic detected",
        );
        assert!(
            until >= now_before + crate::fabric::BROWSER_TOS_BREAKER_BASE_SECS as i64 - 5,
            "unusual-traffic breaker must enforce 6h floor, got until={until} vs now={now_before}"
        );

        let claim_payload = json!({
            "task_id": task_id,
            "lease_token": lease_token,
            "claimant_id": "ext-cb-1:tab:1"
        });

        // Direct handler check returns 429 + circuit_breaker_open: true
        let direct_err = handle_browser_claim(&state_dir, port, &claim_payload)
            .expect_err("claim must be rejected while circuit breaker is open");
        assert_eq!(direct_err.status, 429);
        assert_eq!(direct_err.body["ok"], false);
        assert_eq!(direct_err.body["circuit_breaker_open"], true);
        assert_eq!(direct_err.body["breaker_until_unix"].as_i64(), Some(until));
        assert_eq!(
            direct_err.body["reason"].as_str(),
            Some("Google unusual traffic detected")
        );

        // HTTP POST /workcell/api/claim also returns 429 + circuit_breaker_open: true
        let claim_body = claim_payload.to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/claim HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{claim_body}",
                claim_body.len()
            ),
        );
        assert_eq!(st, 429, "expected HTTP 429 during open breaker, body: {body}");
        let val: Value = serde_json::from_str(&body).expect("429 json");
        assert_eq!(val["ok"], false);
        assert_eq!(val["circuit_breaker_open"], true);
        assert_eq!(val["breaker_until_unix"].as_i64(), Some(until));
        assert_eq!(val["reason"].as_str(), Some("Google unusual traffic detected"));

        // Task must remain running (unclaimed) while breaker is open
        let st_check = Store::open(&state_dir).expect("open store");
        let db_status: String = st_check
            .db
            .query_row(
                "SELECT status FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![&task_id],
                |r| r.get(0),
            )
            .expect("query task status");
        assert_eq!(db_status, "running");
        assert!(active_browser_claim_owner(&state_dir, &task_id).is_none());

        // 2. Fabric-only circuit breaker (local cleared) still rejects POST /workcell/api/claim with 429
        clear_browser_circuit_breaker(&state_dir);
        let reg = crate::fabric::FabricRegistry::open(&fabric_db).expect("open fabric");
        reg.record_surface_abuse_breaker("gemini_web_tasks", None, "fabric captcha gate")
            .expect("trip fabric abuse breaker");
        let (st_fab, _, body_fab) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/claim HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{claim_body}",
                claim_body.len()
            ),
        );
        assert_eq!(
            st_fab, 429,
            "expected HTTP 429 during fabric-only open breaker, body: {body_fab}"
        );
        let val_fab: Value = serde_json::from_str(&body_fab).expect("fabric 429 json");
        assert_eq!(val_fab["ok"], false);
        assert_eq!(val_fab["circuit_breaker_open"], true);
        assert!(val_fab["breaker_until_unix"].as_i64().unwrap_or(0) > crate::neural::now());
        assert_eq!(val_fab["reason"].as_str(), Some("fabric captcha gate"));

        // 3. Clearing the breaker allows POST /workcell/api/claim to succeed with 200
        clear_browser_circuit_breaker(&state_dir);
        let (st_ok, _, body_ok) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/claim HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{claim_body}",
                claim_body.len()
            ),
        );
        assert_eq!(
            st_ok, 200,
            "claim should succeed after breaker clear, body: {body_ok}"
        );
        let ok_val: Value = serde_json::from_str(&body_ok).expect("200 json");
        assert_eq!(ok_val["ok"], true);

        handle.shutdown();
    }

    fn raw_http_request_eof(port: u16, raw_req: &str) -> (u16, String, String) {
        use std::io::{Read, Write};
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set timeout");
        stream.write_all(raw_req.as_bytes()).expect("write req");
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf).into_owned();
        let (hdrs, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = hdrs
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, hdrs.to_owned(), body.to_owned())
    }

    #[test]
    fn http_rejects_crlf_header_injection_in_origin_and_mcp_protocol_version() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (tmp, state_dir, _, _) = setup_workspace_with_active_task();
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir,
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_crlf_test".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        // 1. Bare LF inside Origin header (response-splitting attempt) rejected with 400 and never reflected.
        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://gemini.google.com/?x=\nSet-Cookie: pwn=1\r\n\r\n"
            ),
        );
        assert_eq!(st, 400, "Origin with bare LF must be rejected with 400");
        assert!(!hdrs.contains("Set-Cookie"));
        assert!(!hdrs.contains("Access-Control-Allow-Origin"));

        // 2. Origin with path/query rejected with 400.
        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://gemini.google.com/app?x=1\r\n\r\n"
            ),
        );
        assert_eq!(st, 400, "Origin with path/query must be rejected with 400");
        assert!(!hdrs.contains("Access-Control-Allow-Origin"));

        // 3. Bare LF inside MCP-Protocol-Version rejected with 400 and never reflected.
        let rpc = json!({"jsonrpc":"2.0","id":1,"method":"ping","params":{}}).to_string();
        let (st, hdrs, _) = raw_http_request(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2025-11-25\nX-Injected: pwn\r\nContent-Length: {}\r\n\r\n{rpc}",
                rpc.len()
            ),
        );
        assert_eq!(st, 400, "MCP-Protocol-Version with bare LF must be rejected with 400");
        assert!(!hdrs.contains("X-Injected"));

        // 4. Invalid characters in MCP-Protocol-Version rejected with 400.
        let (st, _, _) = raw_http_request(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2025-11-25 bad/hdr\r\nContent-Length: {}\r\n\r\n{rpc}",
                rpc.len()
            ),
        );
        assert_eq!(st, 400, "MCP-Protocol-Version with spaces/slashes must be rejected");

        // 5. Direct sanitizer checks.
        assert!(sanitize_mcp_protocol_version("2025-11-25").is_some());
        assert!(sanitize_mcp_protocol_version("2025-11-25\r\nEvil: 1").is_none());
        assert!(sanitize_validated_origin(Some("https://gemini.google.com")).is_ok());
        assert!(sanitize_validated_origin(Some("https://gemini.google.com\r\nX: 1")).is_err());
        assert!(format_cors_headers(Some("https://gemini.google.com\nX: 1"), false, false).is_empty());

        handle.shutdown();
    }

    #[test]
    fn http_rejects_request_smuggling_te_cl_duplicate_te_bad_cl_and_truncated_eof() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (tmp, state_dir, _, _) = setup_workspace_with_active_task();
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir,
                    public_base_url: None,
                    allowed_public_hosts: Vec::new(),
                    bootstrap_bearer_token: Some("ap_boot_smuggle_test".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        // 1. Simultaneous Transfer-Encoding + Content-Length -> 400
        let (st, _, _) = raw_http_request(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n0\r\n\r\n"
            ),
        );
        assert_eq!(st, 400, "TE+CL smuggling attempt must be rejected with 400");

        // 2. Duplicate Transfer-Encoding -> 400
        let (st, _, _) = raw_http_request(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
            ),
        );
        assert_eq!(st, 400, "duplicate Transfer-Encoding must be rejected with 400");

        // 3. Malformed / negative Content-Length -> 400
        for bad_cl in ["abc", "-5", "+10", "10, 10", ""] {
            let (st, _, _) = raw_http_request(
                port,
                &format!(
                    "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {bad_cl}\r\n\r\n"
                ),
            );
            assert_eq!(
                st, 400,
                "malformed Content-Length '{bad_cl}' must be rejected with 400"
            );
        }

        // 4. Truncated Content-Length body on EOF -> 400
        let (st, _, _) = raw_http_request_eof(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{\"a\":1}}"
            ),
        );
        assert_eq!(st, 400, "truncated Content-Length EOF body must be rejected with 400");

        // 5. Truncated chunked body on EOF -> 400
        let (st, _, _) = raw_http_request_eof(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n20\r\npartial"
            ),
        );
        assert_eq!(st, 400, "truncated chunked EOF body must be rejected with 400");

        // 6. Valid chunked request succeeds with 200
        let ping_body = json!({"jsonrpc":"2.0","id":7,"method":"ping","params":{}}).to_string();
        let (st, _, body) = raw_http_request(
            port,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{ping_body}\r\n0\r\n\r\n",
                ping_body.len()
            ),
        );
        assert_eq!(st, 200, "valid chunked ping request must succeed, body: {body}");

        handle.shutdown();
    }

    #[test]
    fn non_loopback_auth_unregistered_oauth_client_bounded_oauth_state_and_workcell_post_ct() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (tmp, state_dir, _, _) = setup_workspace_with_active_task();
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let handle = rt
            .block_on(spawn_mcp_gateway(
                0,
                McpGatewayConfig {
                    workspace_root: state_dir,
                    public_base_url: Some("https://secure.trycloudflare.com".to_owned()),
                    allowed_public_hosts: vec!["secure.trycloudflare.com".to_owned()],
                    bootstrap_bearer_token: Some("ap_boot_nonloopback_secret".to_owned()),
                },
            ))
            .expect("spawn gateway");
        let port = handle.port();

        // 1. Non-loopback server/discover, resources/list, prompts/list, ping, and notifications require Bearer auth.
        for rpc in [
            json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"resources/list","params":{}}),
            json!({"jsonrpc":"2.0","id":3,"method":"prompts/list","params":{}}),
            json!({"jsonrpc":"2.0","id":4,"method":"ping","params":{}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        ] {
            let body = rpc.to_string();
            let (st, hdrs, _) = raw_http_request(
                port,
                &format!(
                    "POST /mcp HTTP/1.1\r\nHost: secure.trycloudflare.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            );
            assert_eq!(st, 401, "non-loopback {rpc} without Bearer must return 401");
            assert!(hdrs.contains("WWW-Authenticate: Bearer"));

            let (st_ok, _, _) = raw_http_request(
                port,
                &format!(
                    "POST /mcp HTTP/1.1\r\nHost: secure.trycloudflare.com\r\nAuthorization: Bearer ap_boot_nonloopback_secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            );
            assert!(
                matches!(st_ok, 200 | 202),
                "non-loopback {rpc} WITH valid Bearer must succeed (got {st_ok})"
            );
        }

        // 2. Non-loopback DELETE /mcp without Bearer returns 401.
        let (st, _, _) = raw_http_request(
            port,
            "DELETE /mcp HTTP/1.1\r\nHost: secure.trycloudflare.com\r\n\r\n",
        );
        assert_eq!(st, 401);

        // 3. Unregistered OAuth client_id is rejected on /oauth/authorize.
        let (st, _, body) = raw_http_request(
            port,
            "GET /oauth/authorize?response_type=code&client_id=unregistered-attacker&redirect_uri=https%3A%2F%2Fevil.example%2Fcb&code_challenge=abc123&code_challenge_method=S256 HTTP/1.1\r\nHost: secure.trycloudflare.com\r\n\r\n",
        );
        assert_eq!(st, 400, "unregistered client_id must be rejected: {body}");
        assert!(body.contains("unauthorized_client"));

        // 4. Missing or non-JSON Content-Type on /workcell/api/* POST is rejected with 403 (CSRF simple-request guard).
        let hb_body = json!({"bridge_id":"csrf-test"}).to_string();
        let (st, _, _) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{hb_body}",
                hb_body.len()
            ),
        );
        assert_eq!(st, 403, "missing Content-Type on /workcell/api/* POST must return 403");

        let (st, _, _) = raw_http_request(
            port,
            &format!(
                "POST /workcell/api/bridge/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{hb_body}",
                hb_body.len()
            ),
        );
        assert_eq!(st, 403, "text/plain Content-Type on /workcell/api/* POST must return 403");

        // 5. OAuthState caps clients and tokens and stores SHA-256 hashes (not plaintext).
        let mut oauth = OAuthState::default();
        let now_ms = now_epoch_ms();
        for i in 0..(MAX_OAUTH_CLIENTS + 20) {
            oauth.insert_client(
                format!("cid-{i}"),
                RegisteredOAuthClient {
                    redirect_uris: vec!["https://client.example/cb".to_owned()],
                    client_secret_hash: None,
                },
            );
        }
        assert_eq!(oauth.clients.len(), MAX_OAUTH_CLIENTS);
        assert!(!oauth.clients.contains_key("cid-0"), "oldest client must be evicted");

        for i in 0..(MAX_OAUTH_ACCESS_TOKENS + 15) {
            oauth.insert_access_token(
                &format!("ap_oauth_tok_{i}"),
                IssuedOAuthToken {
                    client_id: "cid-last".to_owned(),
                    scope: DEFAULT_OAUTH_SCOPE.to_owned(),
                    expires_at_ms: now_ms + 60_000,
                },
                now_ms,
            );
        }
        assert_eq!(oauth.access_tokens.len(), MAX_OAUTH_ACCESS_TOKENS);
        assert!(oauth.validate_access_token("ap_oauth_tok_0", now_ms).is_none());
        assert!(oauth
            .validate_access_token(&format!("ap_oauth_tok_{}", MAX_OAUTH_ACCESS_TOKENS + 14), now_ms)
            .is_some());

        handle.shutdown();
    }

    #[test]
    fn handle_browser_claim_enforces_running_ext_count_zero_and_blocks_stale_tab_complete_stream() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let state_dir = tmp.path().join("state_ext_conc");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut tid1 = String::new();
        let mut lease1 = String::new();
        let mut tid2 = String::new();
        let mut lease2 = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_conc" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_conc', 'w_conc', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let r1 = workcell::dispatch_task(
                tx,
                "w_conc",
                "maya",
                "inv_conc",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Task 1".to_owned()),
                    brief: "First browser task".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            let r2 = workcell::dispatch_task(
                tx,
                "w_conc",
                "alex",
                "inv_conc",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Task 2".to_owned()),
                    brief: "Second browser task".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: None,
                    parent_task_id: None,
                },
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='queued' WHERE task_id IN (?1, ?2)",
                rusqlite::params![&r1.task_id, &r2.task_id],
            )?;
            tid1 = r1.task_id;
            lease1 = r1.lease_token;
            tid2 = r2.task_id;
            lease2 = r2.lease_token;
            Ok(())
        })
        .expect("create store");

        // 1. Claiming tid1 succeeds.
        let c1 = handle_browser_claim(
            &state_dir,
            18090,
            &json!({
                "task_id": tid1,
                "lease_token": lease1,
                "claimant_id": "ext-tab-1"
            }),
        )
        .expect("claiming first task should succeed");
        assert_eq!(c1["ok"], true);

        // 2. Claiming tid2 while tid1 is running under chrome_extension MUST fail (running_ext_count > 0).
        let c2_err = handle_browser_claim(
            &state_dir,
            18090,
            &json!({
                "task_id": tid2,
                "lease_token": lease2,
                "claimant_id": "ext-tab-2"
            }),
        )
        .expect_err("second concurrent chrome_extension claim must be rejected");
        assert_eq!(c2_err.status, 409);

        // 3. Stale claimant cannot stream or complete tid1.
        let stale_stream = handle_browser_stream(
            &state_dir,
            &json!({
                "task_id": tid1,
                "lease_token": lease1,
                "claimant_id": "ext-tab-stale",
                "delta": "hijack stream"
            }),
        );
        assert!(stale_stream.is_err(), "stale claimant must be rejected on /stream");

        let stale_comp = handle_browser_complete(
            &state_dir,
            &json!({
                "task_id": tid1,
                "lease_token": lease1,
                "claimant_id": "ext-tab-stale",
                "summary": "hijack complete"
            }),
        )
        .expect_err("stale claimant must be rejected on /complete");
        assert_eq!(stale_comp.status, 409);

        // 4. Active owner completing tid1 frees the slot so tid2 can now be claimed.
        let ok_comp = handle_browser_complete(
            &state_dir,
            &json!({
                "task_id": tid1,
                "lease_token": lease1,
                "claimant_id": "ext-tab-1",
                "summary": "Completed tid1 cleanly"
            }),
        )
        .expect("active owner complete should succeed");
        assert_eq!(ok_comp["status"], "completed");

        let c2_ok = handle_browser_claim(
            &state_dir,
            18090,
            &json!({
                "task_id": tid2,
                "lease_token": lease2,
                "claimant_id": "ext-tab-2"
            }),
        )
        .expect("claiming tid2 after tid1 completes should succeed");
        assert_eq!(c2_ok["ok"], true);

        // 5. Once tid2 fails over to cli_acp_failover, browser /complete and /stream are rejected.
        let st = Store::open(&state_dir).expect("open store");
        st.db
            .execute(
                "UPDATE delegated_tasks SET execution_transport='cli_acp_failover' WHERE task_id=?1",
                rusqlite::params![&tid2],
            )
            .expect("simulate failover");
        let fo_stream = handle_browser_stream(
            &state_dir,
            &json!({
                "task_id": tid2,
                "lease_token": lease2,
                "delta": "late browser delta after failover"
            }),
        );
        assert!(fo_stream.is_err(), "browser /stream must reject task owned by cli_acp_failover");
        let fo_comp = handle_browser_complete(
            &state_dir,
            &json!({
                "task_id": tid2,
                "lease_token": lease2,
                "summary": "late browser complete after failover"
            }),
        )
        .expect_err("browser /complete must reject task owned by cli_acp_failover");
        assert_eq!(fo_comp.status, 409);
    }

    #[test]
    fn hydrate_browser_bridge_runtime_does_not_resurrect_operator_cleared_breaker() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let ws = tmp.path().join("ws_no_resurrect");
        std::fs::create_dir_all(&ws).expect("ws_no_resurrect");
        let key = canonical_workspace_key(&ws);

        let now_s = crate::neural::now();
        // Write a stale disk snapshot that still has an active breaker with cleared_at = 0.
        let stale_disk = BrowserBridgeStatus {
            connected: true,
            bridge_id: Some("ext-stale".to_owned()),
            last_heartbeat_unix: now_s - 5,
            circuit_breaker_until_unix: now_s + 21_600,
            circuit_breaker_reason: Some("stale unusual traffic".to_owned()),
            circuit_breaker_cleared_at_unix: 0,
            ..BrowserBridgeStatus::default()
        };
        std::fs::create_dir_all(key.join(".agents")).expect("create .agents");
        std::fs::write(
            browser_bridge_status_path(&key),
            serde_json::to_string_pretty(&stale_disk).expect("serialize stale"),
        )
        .expect("write stale disk file");

        // In-memory runtime has already observed an operator clear (cleared_at > stale disk's 0).
        let mut rt = BrowserBridgeRuntime {
            status: BrowserBridgeStatus {
                connected: true,
                bridge_id: Some("ext-live".to_owned()),
                last_heartbeat_unix: now_s,
                circuit_breaker_until_unix: 0,
                circuit_breaker_reason: None,
                circuit_breaker_cleared_at_unix: now_s,
                ..BrowserBridgeStatus::default()
            },
            hydrated: true,
            ..BrowserBridgeRuntime::default()
        };

        hydrate_browser_bridge_runtime(&mut rt, &key);
        assert_eq!(
            rt.status.circuit_breaker_until_unix, 0,
            "hydrate_browser_bridge_runtime must NOT resurrect a cleared breaker from stale disk state"
        );
        assert!(rt.status.circuit_breaker_reason.is_none());
        assert_eq!(rt.status.circuit_breaker_cleared_at_unix, now_s);
    }

    #[test]
    fn collect_pending_browser_tasks_uses_active_only_query_skipping_terminal_and_expired_history() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let state_dir = tmp.path().join("state_active_only");
        std::fs::create_dir_all(&state_dir).expect("state_dir");

        let mut active_tid = String::new();
        let _store = Store::create(&state_dir, |tx| {
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_active_q" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_aq', 'w_active_q', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;

            // Seed historical terminal rows and an expired queued row.
            let hist_digest = crate::neural::store::put_bytes(
                tx,
                "application/octet-stream",
                b"HISTORICAL_TERMINAL_BLOB",
            )?;
            for (idx, st_val) in ["completed", "failed", "cancelled"].iter().enumerate() {
                tx.execute(
                    "INSERT INTO delegated_tasks(
                        task_id, work, actor, invocation, outbox_id, surface, status,
                        brief_digest, result_digest, lease_token_hash, lease_expires_at,
                        pid, proc_start_ticks, revision, created, updated
                     ) VALUES(?1,'w_active_q','maya','inv_aq',NULL,'gemini_web_tasks',?2,
                              ?3,NULL,'hash',?4,NULL,NULL,1,?5,?5)",
                    rusqlite::params![
                        format!("wc_hist_{idx}"),
                        st_val,
                        &hist_digest,
                        ts + 600,
                        ts - 100
                    ],
                )?;
            }
            tx.execute(
                "INSERT INTO delegated_tasks(
                    task_id, work, actor, invocation, outbox_id, surface, status,
                    brief_digest, result_digest, lease_token_hash, lease_expires_at,
                    pid, proc_start_ticks, revision, created, updated
                 ) VALUES('wc_expired','w_active_q','maya','inv_aq',NULL,'gemini_web_tasks','queued',
                          ?1,NULL,'hash',?2,NULL,NULL,1,?3,?3)",
                rusqlite::params![&hist_digest, ts - 60, ts - 120],
            )?;

            let r_active = workcell::dispatch_task(
                tx,
                "w_active_q",
                "maya",
                "inv_aq",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "gemini_web_tasks".to_owned(),
                    title: Some("Active queued task".to_owned()),
                    brief: "Only active queued task should be returned".to_owned(),
                    expected_output: Some("Deliverable".to_owned()),
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: Some("task".to_owned()),
                    model: Some("gemini-3.1-pro".to_owned()),
                    parent_task_id: None,
                },
            )?;
            tx.execute(
                "UPDATE delegated_tasks SET status='queued' WHERE task_id=?1",
                rusqlite::params![&r_active.task_id],
            )?;
            active_tid = r_active.task_id;
            Ok(())
        })
        .expect("create store");

        let pending = collect_pending_browser_tasks(&state_dir).expect("collect pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["task_id"], active_tid);
        assert_eq!(pending[0]["surface"], "gemini_web_tasks");
        assert_eq!(pending[0]["execution_transport"], "chrome_extension");
        assert_eq!(pending[0]["requested_model"], "gemini-3.1-pro");
        assert!(pending[0]["acp_bootstrap_prompt"]
            .as_str()
            .is_some_and(|s| s.contains("Only active queued task should be returned")));
    }

    #[cfg(unix)]
    #[test]
    fn workspace_list_blocks_symlink_to_sensitive_dir_after_canonicalization() {
        let (tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();
        let workdir = tmp.path().join("project");
        std::os::unix::fs::symlink(workdir.join(".agents"), workdir.join("safe_alias"))
            .expect("create symlink to .agents");

        let err = handle_workspace_list_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "path": "safe_alias" }),
        )
        .expect_err("symlink pointing to .agents must be rejected after canonicalization");
        assert!(err.contains("denied") || err.contains("sensitive"));
    }

    #[test]
    fn routine_signin_breaker_auto_recovers_on_signed_in_heartbeat_but_abuse_never_does() {
        let _env_lock = workcell::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = ScopedTestEnv::new();
        env.set("AI_PERSONAS_FABRIC_DB", tmp.path().join("fabric.sqlite"));
        let ws = tmp.path().join("ws_signin_recover");
        std::fs::create_dir_all(&ws).expect("ws_signin_recover");

        // 1. Classifier precision: routine login URLs vs genuine abuse/CAPTCHA/lock signals
        let routine_url = "Google account-safety / verification redirect detected (severe): https://accounts.google.com/v3/signin/challenge/pwd?flowEntry=ServiceLogin&flowName=GlifWebSignIn&continue=https%3A%2F%2Fgemini.google.com%2Fsignin";
        assert!(is_routine_signin_breaker_reason(routine_url));
        assert!(is_routine_signin_breaker_reason(
            "Awaiting Google sign-in (https://accounts.google.com/ServiceLogin) — will resume automatically"
        ));
        for hard_abuse in [
            "Google account-safety / verification redirect detected (severe): https://accounts.google.com/ServiceLogin/disabled",
            "Google account-safety / verification redirect detected (severe): https://g.co/verifyaccount",
            "Google unusual traffic detected on https://www.google.com/sorry/index",
            "Google reCAPTCHA verification challenge detected",
            "Google ToS / rate-limit notice: too many requests",
            "https://accounts.google.com/v3/signin/challenge/recaptcha",
        ] {
            assert!(
                !is_routine_signin_breaker_reason(hard_abuse),
                "hard abuse/lock signal must NEVER classify as routine sign-in: {hard_abuse}"
            );
        }

        // 2. Generic model guard treats Gemini Auto as generic (never overwrites Gemini Carbon)
        assert!(is_generic_browser_model("Gemini Auto"));
        assert!(is_generic_browser_model("Gemini · Auto"));
        assert!(!should_replace_detected_model(Some("Gemini Carbon"), "Gemini Auto"));
        assert!(should_replace_detected_model(Some("Gemini Auto"), "Gemini Carbon"));

        // 3. Routine sign-in breaker pauses dispatch without recording a hard abuse strike,
        //    and auto-recovers once a live Gemini tab sends signed_in_ready: true.
        let until = trigger_browser_circuit_breaker(&ws, 3600, routine_url);
        assert!(until > crate::neural::now());
        assert!(browser_circuit_breaker_state(&ws).is_some());

        // Heartbeat WITHOUT signed_in_ready must NOT clear the routine sign-in pause
        let hb_not_ready = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-signin-test",
                "browser": "Chrome",
                "extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
                "active_gemini_tabs": 1,
                "signed_in_ready": false
            }),
        );
        assert!(hb_not_ready.circuit_breaker_until_unix > crate::neural::now());

        // Heartbeat WITH signed_in_ready: true auto-clears the routine sign-in pause
        let hb_ready = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-signin-test",
                "browser": "Chrome",
                "extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
                "active_gemini_tabs": 1,
                "detected_model": "Gemini Carbon",
                "detected_plan": "ultra",
                "signed_in_ready": true
            }),
        );
        assert_eq!(hb_ready.circuit_breaker_until_unix, 0);
        assert!(hb_ready.circuit_breaker_cleared_at_unix > 0);
        assert!(browser_circuit_breaker_state(&ws).is_none());

        // 4. Genuine abuse breaker (unusual traffic / sorry) must NEVER auto-clear on signed_in_ready: true
        let abuse_until = trigger_browser_circuit_breaker(
            &ws,
            21600,
            "Google unusual traffic detected on https://www.google.com/sorry/index",
        );
        assert!(abuse_until > crate::neural::now());
        let hb_after_abuse = update_browser_bridge_heartbeat(
            &ws,
            &json!({
                "bridge_id": "ext-signin-test",
                "browser": "Chrome",
                "extension_version": EXPECTED_BROWSER_EXTENSION_VERSION,
                "active_gemini_tabs": 1,
                "signed_in_ready": true
            }),
        );
        assert!(
            hb_after_abuse.circuit_breaker_until_unix > crate::neural::now(),
            "genuine unusual-traffic abuse breaker must NEVER auto-clear on signed_in_ready"
        );
        clear_browser_circuit_breaker(&ws);
    }
}
