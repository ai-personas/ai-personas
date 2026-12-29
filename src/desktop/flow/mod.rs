//! Live Inter-Persona & Command Execution Flow Module.
//!
//! Provides a 100%-data-grounded, WAL-safe, zero-polling projection of:
//! - Accepted persona turn decisions (`invocations WHERE state='accepted'`)
//! - Completed and live running commands (`versions(kind='command_run')` + live `outbox`)
//!   with deterministic `Command Output ↻ Next Turn` linking via `participation` cursors
//! - All four deduplicated inter-persona & self relay channels (direct messages &
//!   coordination, command self-loops, cross-persona file handoffs, and deliveries/reviews)
//! - Bounded UI-thread LRU caching and lazy on-demand full stream/response/exchange loading.

pub mod ledger;

pub use ledger::FlowWorker;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DETAIL_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;
const DETAIL_CACHE_MAX_ENTRIES: usize = 32;
const DETAIL_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(15);

/// Normalized destination of a flow relay.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RelayTarget {
    Peer(String),
    SelfLoop { turn: u64, streak: u32 },
    User,
    Team(String),
    Operator(String),
    Runtime,
    Workcell(String),
}

impl RelayTarget {
    /// Returns the target persona ID when this relay is addressed directly to a peer persona.
    pub fn peer_id(&self) -> Option<&str> {
        match self {
            Self::Peer(id) => Some(id.as_str()),
            _ => None,
        }
    }
}

/// Primary classification for each deduplicated relay entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FlowRelayKind {
    Command,
    Message,
    Handoff,
    FileHandoff,
    Delivery,
    Review,
    Agreement,
    Workcell,
}

/// Deterministic link from a command's output to the next accepted turn of the same persona
/// whose participation cursor consumed the command's `tool_result` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NextTurnReaction {
    pub invocation_id: String,
    pub turn_no: u64,
    pub accepted_at: i64,
    pub work_status: String,
    pub work_reason: String,
    pub continuation_kind: String,
    pub continuation_detail: String,
    pub next_tools: Vec<String>,
}

/// Grounded summary of a completed `command_run` receipt or a live `outbox` command.
#[derive(Clone, Debug)]
pub struct CommandRunSummary {
    pub id: u64,
    pub seq: Option<i64>,
    pub created: i64,
    pub work_id: String,
    pub actor: String,
    pub invocation_id: Option<String>,
    pub receipt_handle: String,
    pub receipt_digest: String,
    pub tool: String,
    pub program: String,
    pub command_line: String,
    pub directory_mode: String,
    pub working_directory: String,
    pub exit_code: Option<i64>,
    pub signal: Option<i64>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub success: bool,
    pub problem: bool,
    pub is_live: bool,
    pub live_state: String,
    pub elapsed_ms: Option<u64>,
    pub error: Option<String>,
    pub stdout_preview: String,
    pub stderr_preview: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_complete: bool,
    pub stderr_complete: bool,
    pub stdout_object: Option<String>,
    pub stderr_object: Option<String>,
    pub outputs: Vec<String>,
    pub missing_outputs: Vec<String>,
    pub receiving_delivery: Option<String>,
    pub next_turn: Option<NextTurnReaction>,
}

impl CommandRunSummary {
    pub fn detail_key(&self) -> FlowDetailKey {
        FlowDetailKey::CommandStreams {
            receipt_digest: self.receipt_digest.clone(),
            stdout_object: self.stdout_object.clone(),
            stderr_object: self.stderr_object.clone(),
        }
    }
}

/// Grounded summary of an accepted `DecisionV5` turn (`invocations WHERE state='accepted'`).
#[derive(Clone, Debug)]
pub struct TurnResponseSummary {
    pub invocation_id: String,
    pub work_id: String,
    pub actor: String,
    pub created: i64,
    pub updated: i64,
    pub response_digest: String,
    pub headline: String,
    pub reply: Option<String>,
    pub work_status: String,
    pub work_reason: String,
    pub continuation_kind: String,
    pub continuation_detail: String,
    pub stance_effect: Option<String>,
    pub reply_to: Option<String>,
    pub maintenance_summary: Option<String>,
    pub next_model_summary: Option<String>,
    pub appraisal_choice: Option<String>,
    pub working_note: Option<String>,
    pub op_tools: Vec<String>,
}

impl TurnResponseSummary {
    pub fn detail_key(&self) -> FlowDetailKey {
        FlowDetailKey::TurnResponse {
            response_digest: self.response_digest.clone(),
        }
    }
}

/// One deduplicated chronological relay across messages, commands, file handoffs,
/// deliveries, and reviews.
#[derive(Clone, Debug)]
pub struct FlowRelay {
    pub id: u64,
    pub seq: Option<i64>,
    pub created: i64,
    pub work_id: String,
    pub from_actor: String,
    pub from_is_operator: bool,
    pub to: RelayTarget,
    pub kind: FlowRelayKind,
    pub is_self_loop: bool,
    pub kind_badge: String,
    pub headline: String,
    pub body_preview: String,
    pub full_body: Option<String>,
    pub event_digest: Option<String>,
    pub reply_to: Option<String>,
    pub command: Option<Arc<CommandRunSummary>>,
    pub response: Option<Arc<TurnResponseSummary>>,
    pub file_paths: Vec<String>,
    pub references: Vec<String>,
    pub verdict: Option<String>,
    pub problem: bool,
}

impl FlowRelay {
    pub fn detail_key(&self) -> Option<FlowDetailKey> {
        if let Some(cmd) = &self.command {
            if !cmd.receipt_digest.is_empty()
                || cmd.stdout_object.is_some()
                || cmd.stderr_object.is_some()
            {
                return Some(cmd.detail_key());
            }
        }
        if let Some(digest) = &self.event_digest {
            if !digest.is_empty() {
                return Some(FlowDetailKey::PeerExchange {
                    event_digest: digest.clone(),
                });
            }
        }
        if let Some(resp) = &self.response {
            if !resp.response_digest.is_empty() {
                return Some(resp.detail_key());
            }
        }
        None
    }
}

/// Most recent non-self-loop passing event (globally or within a single work).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HottestHandoff {
    pub relay_id: u64,
    pub seq: Option<i64>,
    pub created: i64,
    pub work_id: String,
    pub from: String,
    pub to: String,
    pub kind_badge: String,
    pub headline: String,
    pub snippet: String,
    pub file_path: Option<String>,
}

/// Per-persona flow summary. `recent_responses` and `recent_commands` are ordered newest-first
/// (index 0 matches `last_response` / `last_command`).
#[derive(Clone, Debug, Default)]
pub struct PersonaFlowSummary {
    pub last_response: Option<Arc<TurnResponseSummary>>,
    pub recent_responses: Vec<Arc<TurnResponseSummary>>,
    pub last_command: Option<Arc<CommandRunSummary>>,
    pub recent_commands: Vec<Arc<CommandRunSummary>>,
    pub live_command: Option<Arc<CommandRunSummary>>,
    pub last_passed_to: Option<RelayTarget>,
    pub last_passed_relay_id: Option<u64>,
    pub last_passed_seq: Option<i64>,
    pub last_passed_created: Option<i64>,
    pub last_passed_snippet: Option<String>,
    pub self_iteration_streak: u32,
    pub sent_by_peer: BTreeMap<String, u32>,
    pub recv_by_peer: BTreeMap<String, u32>,
}

/// Directional inter-persona aggregate edge (`from -> to`) synthesized in O(N) during `publish()`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PairFlowEdge {
    pub from: String,
    pub to: String,
    pub total: u32,
    pub messages: u32,
    pub handoffs: u32,
    pub deliveries: u32,
    pub reviews: u32,
    pub agreements: u32,
    pub problem_count: u32,
    pub latest_relay_id: Option<u64>,
    pub latest_created: i64,
    pub latest_kind: Option<FlowRelayKind>,
    pub latest_headline: Option<String>,
    pub file_count: u32,
}

/// Immutable snapshot of the inter-persona & command execution flow ledger.
///
/// `relays` is ordered chronologically (oldest to newest, with live `outbox` commands
/// at the newest end), matching `FileRevisionLedger::revisions`.
#[derive(Clone, Debug, Default)]
pub struct FlowLedger {
    pub generation: u64,
    pub has_older: bool,
    pub relays: Arc<Vec<FlowRelay>>,
    pub by_persona: BTreeMap<String, PersonaFlowSummary>,
    pub by_persona_work: HashMap<(String, String), PersonaFlowSummary>,
    pub pair_edges: BTreeMap<(String, String), PairFlowEdge>,
    pub relay_indices_by_persona: BTreeMap<String, Vec<usize>>,
    pub relay_indices_by_work: BTreeMap<String, Vec<usize>>,
    pub hottest_handoff: Option<HottestHandoff>,
    pub hottest_handoff_by_work: BTreeMap<String, HottestHandoff>,
    pub hottest_peer_handoff: Option<HottestHandoff>,
    pub hottest_peer_handoff_by_work: BTreeMap<String, HottestHandoff>,
    pub total_commands: usize,
    pub(crate) relay_index_by_seq: Arc<HashMap<i64, usize>>,
}

impl FlowLedger {
    pub fn persona(&self, id: &str) -> Option<&PersonaFlowSummary> {
        self.by_persona.get(id)
    }

    pub fn persona_for_work(&self, id: &str, work_id: &str) -> Option<&PersonaFlowSummary> {
        self.by_persona_work
            .get(&(id.to_owned(), work_id.to_owned()))
    }

    pub fn persona_for_scope(
        &self,
        id: &str,
        scope_work: Option<&str>,
    ) -> Option<&PersonaFlowSummary> {
        match scope_work {
            Some(wid) => self.persona_for_work(id, wid),
            None => self.persona(id),
        }
    }

    /// O(log E) lookup of directional flow aggregates between personas `a` and `b`:
    /// returns `(outbound a -> b, inbound b -> a)`.
    pub fn pair_summary(&self, a: &str, b: &str) -> (Option<&PairFlowEdge>, Option<&PairFlowEdge>) {
        if self.pair_edges.is_empty() || a == b {
            return (None, None);
        }
        let ab = self.pair_edges.get(&(a.to_owned(), b.to_owned()));
        let ba = self.pair_edges.get(&(b.to_owned(), a.to_owned()));
        (ab, ba)
    }

    pub fn relay_by_seq(&self, seq: i64) -> Option<&FlowRelay> {
        let &idx = self.relay_index_by_seq.get(&seq)?;
        self.relays.get(idx)
    }

    pub fn hottest_for_work(&self, work: Option<&str>) -> Option<&HottestHandoff> {
        match work {
            Some(work_id) => self.hottest_handoff_by_work.get(work_id),
            None => self.hottest_handoff.as_ref(),
        }
    }

    /// Most recent inter-persona peer handoff (`persona -> RelayTarget::Peer(other_persona)`,
    /// excluding commands, self-loops, broadcasts, and user/operator relays), globally or
    /// scoped to `work`.
    pub fn hottest_peer_handoff_for(&self, work: Option<&str>) -> Option<&HottestHandoff> {
        match work {
            Some(work_id) => self.hottest_peer_handoff_by_work.get(work_id),
            None => self.hottest_peer_handoff.as_ref(),
        }
    }

    pub fn persona_relay_indices(&self, id: &str) -> &[usize] {
        self.relay_indices_by_persona
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn work_relay_indices(&self, work: &str) -> &[usize] {
        self.relay_indices_by_work
            .get(work)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// Content-addressed key for lazy on-demand expansion in the UI.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FlowDetailKey {
    CommandStreams {
        receipt_digest: String,
        stdout_object: Option<String>,
        stderr_object: Option<String>,
    },
    TurnResponse {
        response_digest: String,
    },
    PeerExchange {
        event_digest: String,
    },
}

/// Expanded full detail loaded off-thread with strict byte caps.
#[derive(Clone, Debug)]
pub enum FlowDetail {
    CommandStreams {
        full_command_line: String,
        stdout_text: String,
        stdout_total_bytes: u64,
        stdout_truncated: bool,
        stderr_text: String,
        stderr_total_bytes: u64,
        stderr_truncated: bool,
        heap_bytes: usize,
    },
    TurnResponse {
        headline: String,
        work_reason: String,
        continuation_detail: String,
        stance_effect: Option<String>,
        reply_to: Option<String>,
        maintenance_summary: Option<String>,
        next_model_summary: Option<String>,
        appraisal_choice: Option<String>,
        working_note: Option<String>,
        operations: Vec<(String, String, String)>,
        heap_bytes: usize,
    },
    PeerExchange {
        full_text: String,
        references: Vec<String>,
        reply_to: Option<String>,
        heap_bytes: usize,
    },
}

impl FlowDetail {
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::CommandStreams { heap_bytes, .. }
            | Self::TurnResponse { heap_bytes, .. }
            | Self::PeerExchange { heap_bytes, .. } => *heap_bytes,
        }
    }
}

struct DetailLruNode {
    key: FlowDetailKey,
    value: Arc<FlowDetail>,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Self-contained UI-thread byte- and entry-bounded LRU cache (16 MiB / 128 entries)
/// for lazy `FlowDetail` expansions.
pub struct FlowDetailCache {
    index: HashMap<FlowDetailKey, usize>,
    nodes: Vec<Option<DetailLruNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    total_bytes: usize,
    max_bytes: usize,
    max_entries: usize,
    in_flight: HashMap<FlowDetailKey, Instant>,
}

impl Default for FlowDetailCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FlowDetailCache {
    pub fn new() -> Self {
        Self {
            index: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            total_bytes: 0,
            max_bytes: DETAIL_CACHE_MAX_BYTES,
            max_entries: DETAIL_CACHE_MAX_ENTRIES,
            in_flight: HashMap::new(),
        }
    }

    /// Non-mutating read-only lookup for UI paint passes (does not enqueue a fetch).
    pub fn peek(&self, key: &FlowDetailKey) -> Option<&Arc<FlowDetail>> {
        let &idx = self.index.get(key)?;
        self.nodes[idx].as_ref().map(|node| &node.value)
    }

    /// Returns cached detail if present (updating LRU recency); otherwise enqueues a
    /// single background fetch on `worker` and returns `None`.
    pub fn get_or_request(
        &mut self,
        key: FlowDetailKey,
        worker: &FlowWorker,
    ) -> Option<Arc<FlowDetail>> {
        if let Some(&idx) = self.index.get(&key) {
            self.move_to_front(idx);
            return self.nodes[idx].as_ref().map(|node| Arc::clone(&node.value));
        }
        let now = Instant::now();
        if self.in_flight.len() > 32 {
            self.in_flight.retain(|_, sent_at| {
                now.saturating_duration_since(*sent_at) < DETAIL_IN_FLIGHT_TIMEOUT
            });
        }
        let already_pending = self.in_flight.get(&key).is_some_and(|sent_at| {
            now.saturating_duration_since(*sent_at) < DETAIL_IN_FLIGHT_TIMEOUT
        });
        if !already_pending {
            if worker.request_detail(key.clone()) {
                self.in_flight.insert(key, now);
            } else {
                self.in_flight.remove(&key);
            }
        }
        None
    }

    /// Inserts a completed detail result from `FlowWorker::poll()` and enforces LRU bounds.
    pub fn insert(&mut self, key: FlowDetailKey, detail: Arc<FlowDetail>) {
        self.in_flight.remove(&key);
        let bytes = detail.heap_bytes().max(64);
        if let Some(&idx) = self.index.get(&key) {
            if let Some(node) = self.nodes[idx].as_mut() {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(node.bytes)
                    .saturating_add(bytes);
                node.value = detail;
                node.bytes = bytes;
            }
            self.move_to_front(idx);
            self.evict_if_needed();
            return;
        }

        let node = DetailLruNode {
            key: key.clone(),
            value: detail,
            bytes,
            prev: None,
            next: None,
        };
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        };

        self.push_front(idx);
        self.index.insert(key, idx);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.evict_if_needed();
    }

    pub fn is_loading(&self, key: &FlowDetailKey) -> bool {
        self.in_flight
            .get(key)
            .is_some_and(|sent_at| sent_at.elapsed() < DETAIL_IN_FLIGHT_TIMEOUT)
    }

    #[allow(dead_code)]
    pub fn clear_in_flight(&mut self) {
        self.in_flight.clear();
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = match self.nodes[idx].as_mut() {
            Some(node) => (node.prev.take(), node.next.take()),
            None => return,
        };

        if let Some(p) = prev {
            if let Some(pnode) = self.nodes[p].as_mut() {
                pnode.next = next;
            }
        } else {
            self.head = next;
        }

        if let Some(n) = next {
            if let Some(nnode) = self.nodes[n].as_mut() {
                nnode.prev = prev;
            }
        } else {
            self.tail = prev;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(hnode) = self.nodes[h].as_mut() {
                hnode.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn pop_back(&mut self) -> bool {
        let Some(idx) = self.tail else {
            return false;
        };
        self.unlink(idx);
        if let Some(node) = self.nodes[idx].take() {
            self.index.remove(&node.key);
            self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
            self.free.push(idx);
            true
        } else {
            false
        }
    }

    fn evict_if_needed(&mut self) {
        while self.index.len() > 1
            && (self.index.len() > self.max_entries || self.total_bytes > self.max_bytes)
        {
            if !self.pop_back() {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Smart output preview & compact elapsed/directory formatting helpers
// ---------------------------------------------------------------------------

/// Formats an elapsed duration in milliseconds for compact UI badges.
///
/// SQLite `command_run` `started`/`finished` timestamps are integer Unix seconds,
/// so `ms == 0` represents a sub-second run (`"<1s"`), never literally `"0ms"`.
pub fn format_elapsed_ms(ms: u64) -> String {
    if ms == 0 {
        "<1s".to_owned()
    } else if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        if ms.is_multiple_of(1_000) {
            format!("{}s", ms / 1_000)
        } else {
            format!("{:.1}s", ms as f64 / 1_000.0)
        }
    } else {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1_000)
    }
}

/// Formats a command's execution directory label without duplicating redundant
/// mode/leaf segments (e.g. `directory_mode = "workspace"` with
/// `working_directory = ".../workspace"` renders as `"workspace"`, never
/// `"workspace · workspace"`).
pub fn format_directory_label(directory_mode: &str, working_directory: &str) -> String {
    let mode = directory_mode.trim();
    let dir_trimmed = working_directory.trim().trim_end_matches(['/', '\\']);
    let leaf = dir_trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(dir_trimmed);

    match (mode.is_empty(), leaf.is_empty()) {
        (true, true) => String::new(),
        (false, true) => mode.to_owned(),
        (true, false) => leaf.to_owned(),
        (false, false) => {
            if leaf.eq_ignore_ascii_case(mode) {
                mode.to_owned()
            } else {
                format!("{mode} \u{00b7} {leaf}")
            }
        }
    }
}

/// Extracts a concise, human-meaningful single-line preview from command output.
///
/// - Skips blank lines and pure punctuation/brace/delimiter lines (`{`, `}`, `},`, `],`,
///   `---`, `===`, `"`, etc.).
/// - For JSON-like output (pretty-printed or compact, even when truncated), collects up
///   to 3 informative leaf key-value pairs (`key: value`) joined by `" · "`, cleaning
///   redundant quotes and trailing commas and clipping cleanly to `max_chars`.
/// - For non-JSON output, prefers the last short summary line containing pass/fail/error/
///   found/violations signals, or otherwise the first non-delimiter line, collapsed to a
///   single line and clipped to `max_chars`.
/// - If every line consists solely of punctuation, falls back to the first non-empty
///   trimmed line.
pub fn meaningful_output_line(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    if looks_like_json(trimmed) {
        let kv_items = extract_json_kv_pairs(trimmed, 3);
        if !kv_items.is_empty() {
            return join_json_items(&kv_items, max_chars);
        }
        let scalar_items = extract_json_scalars(trimmed, 3);
        if !scalar_items.is_empty() {
            return join_json_items(&scalar_items, max_chars);
        }
    }

    if let Some(summary) = trimmed
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !is_delimiter_only_line(line) && is_summary_line(line))
    {
        return clip_single_line(summary, max_chars);
    }

    if let Some(first_meaningful) = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !is_delimiter_only_line(line))
    {
        return clip_single_line(first_meaningful, max_chars);
    }

    trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| clip_single_line(line, max_chars))
        .unwrap_or_default()
}

fn is_delimiter_only_line(line: &str) -> bool {
    let t = line.trim();
    t.is_empty()
        || t.chars().all(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '{' | '}'
                        | '['
                        | ']'
                        | '('
                        | ')'
                        | ','
                        | ';'
                        | ':'
                        | '-'
                        | '='
                        | '_'
                        | '*'
                        | '/'
                        | '\\'
                        | '|'
                        | '"'
                        | '\''
                        | '`'
                        | '~'
                        | '+'
                )
        })
}

fn looks_like_json(trimmed: &str) -> bool {
    let mut chars = trimmed.chars();
    match chars.next() {
        Some('{') => {
            let rest = chars.as_str().trim_start();
            rest.is_empty() || rest.starts_with('"') || rest.starts_with('}')
        }
        Some('[') => {
            let rest = chars.as_str().trim_start();
            if rest.is_empty()
                || rest.starts_with(']')
                || rest.starts_with('{')
                || rest.starts_with('[')
                || rest.starts_with('"')
            {
                return true;
            }
            let token_end = rest
                .find(|c: char| c == ',' || c == ']' || c.is_whitespace())
                .unwrap_or(rest.len());
            let token = &rest[..token_end];
            if matches!(token, "true" | "false" | "null")
                || (!token.is_empty() && is_json_number_token(token))
            {
                let after = rest[token_end..].trim_start();
                return after.is_empty()
                    || after.starts_with(',')
                    || (after.starts_with(']') && after[1..].trim().is_empty());
            }
            false
        }
        _ => false,
    }
}

fn is_json_number_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    let mut i = 0;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    let start_digits = i;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == start_digits {
        return false;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

fn skip_ascii_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn parse_json_hex4(s: &str) -> Option<u16> {
    let hex = s.as_bytes().get(..4)?;
    let mut val = 0u16;
    for &b in hex {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
        val = (val << 4) | digit;
    }
    Some(val)
}

fn read_json_string(s: &str, start_quote: usize) -> (String, usize) {
    let mut out = String::new();
    let body = &s[start_quote + 1..];
    let mut i = 0usize;
    while i < body.len() {
        let Some(ch) = body[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch == '"' {
            return (out, start_quote + 1 + i);
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = body[i..].chars().next() else {
            break;
        };
        i += esc.len_utf8();
        match esc {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' | 'f' | 'n' | 'r' | 't' => out.push(' '),
            'u' => {
                if let Some(code) = parse_json_hex4(&body[i..]) {
                    i += 4;
                    if (0xD800..=0xDBFF).contains(&code) {
                        if body[i..].starts_with("\\u") {
                            if let Some(low) = parse_json_hex4(&body[i + 2..]) {
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    i += 6;
                                    let combined = 0x10000
                                        + (((code as u32 - 0xD800) << 10)
                                            | (low as u32 - 0xDC00));
                                    if let Some(decoded) = char::from_u32(combined) {
                                        out.push(decoded);
                                        continue;
                                    }
                                }
                            }
                        }
                        out.push('\u{FFFD}');
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        out.push('\u{FFFD}');
                    } else if let Some(decoded) = char::from_u32(code as u32) {
                        if decoded.is_control() {
                            out.push(' ');
                        } else {
                            out.push(decoded);
                        }
                    }
                } else {
                    out.push('\\');
                    out.push('u');
                }
            }
            other => out.push(other),
        }
    }
    (out, s.len())
}

fn scan_json_primitive_end(s: &str, start: usize) -> usize {
    for (rel_idx, ch) in s[start..].char_indices() {
        if matches!(ch, ',' | '}' | ']') || ch.is_whitespace() {
            return start + rel_idx;
        }
    }
    s.len()
}

fn extract_json_kv_pairs(s: &str, max_items: usize) -> Vec<String> {
    let mut limit = s.len().min(65_536);
    while limit > 0 && !s.is_char_boundary(limit) {
        limit -= 1;
    }
    let slice = &s[..limit];
    let bytes = slice.as_bytes();
    let mut primary: Vec<String> = Vec::with_capacity(max_items);
    let mut secondary: Vec<String> = Vec::with_capacity(max_items);
    let mut i = 0usize;

    while i < bytes.len() && primary.len() < max_items {
        let Some(rel_q) = slice[i..].find('"') else {
            break;
        };
        let q_start = i + rel_q;
        let (key_raw, after_key) = read_json_string(slice, q_start);
        let mut j = skip_ascii_ws(bytes, after_key);

        if bytes.get(j) != Some(&b':') {
            i = after_key;
            continue;
        }
        j = skip_ascii_ws(bytes, j + 1);
        if j >= bytes.len() {
            break;
        }

        let key = collapse_ws_owned(&key_raw);
        match bytes[j] {
            b'{' | b'[' => {
                let close = if bytes[j] == b'{' { b'}' } else { b']' };
                let after_open = skip_ascii_ws(bytes, j + 1);
                if bytes.get(after_open) == Some(&close) {
                    if !key.is_empty() {
                        let empty_lit = if close == b'}' { "{}" } else { "[]" };
                        primary.push(format!("{key}: {empty_lit}"));
                    }
                    i = after_open + 1;
                } else {
                    i = j + 1;
                }
            }
            b'"' => {
                let (val_raw, after_val) = read_json_string(slice, j);
                let val = collapse_ws_owned(&val_raw);
                if !key.is_empty() {
                    if val.is_empty() {
                        if secondary.len() < max_items {
                            secondary.push(format!("{key}: \"\""));
                        }
                    } else {
                        primary.push(format!("{key}: {val}"));
                    }
                }
                i = after_val;
            }
            _ => {
                let val_end = scan_json_primitive_end(slice, j);
                let val = slice[j..val_end].trim();
                if !key.is_empty() && !val.is_empty() && val != "\u{2026}" {
                    if val == "null" {
                        if secondary.len() < max_items {
                            secondary.push(format!("{key}: null"));
                        }
                    } else {
                        primary.push(format!("{key}: {val}"));
                    }
                }
                i = if val_end > j {
                    val_end
                } else {
                    slice[j..]
                        .chars()
                        .next()
                        .map_or(slice.len(), |ch| j + ch.len_utf8())
                };
            }
        }
    }

    if primary.len() < max_items {
        for item in secondary {
            if primary.len() >= max_items {
                break;
            }
            primary.push(item);
        }
    }
    primary
}

fn extract_json_scalars(s: &str, max_items: usize) -> Vec<String> {
    let mut limit = s.len().min(16_384);
    while limit > 0 && !s.is_char_boundary(limit) {
        limit -= 1;
    }
    let slice = &s[..limit];
    let bytes = slice.as_bytes();
    let mut out: Vec<String> = Vec::with_capacity(max_items);
    let mut i = 0usize;

    while i < bytes.len() && out.len() < max_items {
        i = skip_ascii_ws(bytes, i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'{' | b'}' | b'[' | b']' | b',' | b':' => {
                i += 1;
            }
            b'"' => {
                let (raw, after) = read_json_string(slice, i);
                let next = skip_ascii_ws(bytes, after);
                if bytes.get(next) != Some(&b':') {
                    let clean = collapse_ws_owned(&raw);
                    if !clean.is_empty() {
                        out.push(clean);
                    }
                }
                i = after;
            }
            _ => {
                let end = scan_json_primitive_end(slice, i);
                let tok = slice[i..end].trim();
                if !tok.is_empty() && tok != "\u{2026}" && !is_delimiter_only_line(tok) {
                    out.push(tok.to_owned());
                }
                i = if end > i {
                    end
                } else {
                    slice[i..]
                        .chars()
                        .next()
                        .map_or(slice.len(), |ch| i + ch.len_utf8())
                };
            }
        }
    }
    out
}

fn join_json_items(items: &[String], max_chars: usize) -> String {
    const SEP: &str = " \u{00b7} ";
    const SEP_CHARS: usize = 3;

    let mut joined = String::new();
    let mut joined_chars = 0usize;

    for item in items {
        let clean = collapse_ws_owned(item);
        if clean.is_empty() {
            continue;
        }
        let item_chars = clean.chars().count();
        if joined.is_empty() {
            joined = clean;
            joined_chars = item_chars;
            if joined_chars >= max_chars {
                break;
            }
        } else {
            let fits = joined_chars + SEP_CHARS + item_chars <= max_chars;
            let room_for_partial = joined_chars + SEP_CHARS + 10 <= max_chars;
            if !fits && !room_for_partial {
                break;
            }
            joined.push_str(SEP);
            joined.push_str(&clean);
            joined_chars += SEP_CHARS + item_chars;
            if joined_chars >= max_chars {
                break;
            }
        }
    }

    clip_single_line(&joined, max_chars)
}

fn is_summary_line(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.chars().count() > 180 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("ok")
        && lower
            .as_bytes()
            .get(2)
            .is_none_or(|b| !b.is_ascii_alphanumeric())
    {
        return true;
    }
    if lower.contains("all ok")
        || lower.contains("[ok]")
        || lower.contains("result: ok")
        || lower.contains("status: ok")
    {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word,
                "pass"
                    | "passed"
                    | "passing"
                    | "fail"
                    | "failed"
                    | "failing"
                    | "failure"
                    | "failures"
                    | "error"
                    | "errors"
                    | "found"
                    | "violation"
                    | "violations"
                    | "exception"
                    | "panic"
                    | "panicked"
                    | "fatal"
                    | "succeeded"
                    | "success"
            ) || (word.len() > 5 && word.ends_with("error") && word != "terror")
                || (word.len() > 9 && word.ends_with("exception"))
        })
}

fn collapse_ws_owned(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    let mut prev_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                prev_ws = true;
            }
        } else {
            if prev_ws && !out.is_empty() {
                out.push(' ');
            }
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn clip_single_line(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut collapsed = String::new();
    let mut prev_ws = true;
    let mut count = 0usize;
    let mut truncated = false;

    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                prev_ws = true;
            }
        } else {
            let need_space = prev_ws && !collapsed.is_empty();
            let add = if need_space { 2 } else { 1 };
            if count + add > max_chars {
                truncated = true;
                break;
            }
            if need_space {
                collapsed.push(' ');
                count += 1;
            }
            collapsed.push(ch);
            count += 1;
            prev_ws = false;
        }
    }

    if !truncated {
        return collapsed;
    }

    let target = max_chars.saturating_sub(1);
    let mut out = String::new();
    for ch in collapsed.chars().take(target) {
        out.push(ch);
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('\u{2026}');
    out
}
