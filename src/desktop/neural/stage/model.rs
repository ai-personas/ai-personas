//! The Stage read model: one connected projection of personas → what they are
//! doing now → the work they share → outcomes & what they deliver. It is built
//! on the monitor thread from each workspace refresh, so the UI thread only
//! paints an `Arc<StageModel>` and stays at 0 Hz while the workspace is quiet.
use super::super::{
    data::{self, HydrationState, SharedVec},
    s, title, widgets,
};
use crate::desktop::{design, theme};
use ai_personas::{
    neural::live::{LivePreviewKind, Progress, RunnerObservation},
    persona_model::{Evaluation, FeatureContract},
};
use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, OnceLock},
};

fn standard_contract() -> &'static FeatureContract {
    static CONTRACT: OnceLock<FeatureContract> = OnceLock::new();
    CONTRACT.get_or_init(FeatureContract::standard)
}

const TIMELINE_COALESCE_CHUNK_MAX: usize = 256;
const TIMELINE_MAX_ENTRIES: usize = 2_000;
const TIMELINE_FULL_TEXT_MAX_CHARS: usize = 2_048;

/// Persistent chunked timeline storing `Arc<Entry>` oldest-first in immutable
/// chunk buffers (`VecDeque<Arc<Vec<Arc<Entry>>>>`). Prepending backfill chunks
/// or appending live batches copies only the small chunk directory (`O(chunks)`)
/// rather than reallocating all `N` entries (`O(N²)` across sequential chunks),
/// even while the UI thread holds an `Arc<StageModel>` snapshot.
#[derive(Clone, Debug, Default)]
pub(crate) struct Timeline {
    chunks: VecDeque<Arc<Vec<Arc<Entry>>>>,
    offsets: Vec<usize>,
}

impl Timeline {
    pub(crate) fn len(&self) -> usize {
        self.offsets.last().copied().unwrap_or(0)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn first(&self) -> Option<&Arc<Entry>> {
        self.chunks.front().and_then(|c| c.first())
    }

    pub(crate) fn last(&self) -> Option<&Arc<Entry>> {
        self.chunks.back().and_then(|c| c.last())
    }

    pub(crate) fn get(&self, idx: usize) -> Option<&Arc<Entry>> {
        if idx >= self.len() {
            return None;
        }
        let c_idx = self
            .offsets
            .partition_point(|&off| off <= idx)
            .saturating_sub(1);
        let local = idx.checked_sub(*self.offsets.get(c_idx)?)?;
        self.chunks.get(c_idx).and_then(|c| c.get(local))
    }

    pub(crate) fn binary_search_by_seq(&self, seq: i64) -> Result<usize, usize> {
        if self.chunks.is_empty() {
            return Err(0);
        }
        let mut lo = 0usize;
        let mut hi = self.chunks.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.chunks[mid].last().is_some_and(|e| e.seq < seq) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= self.chunks.len() {
            return Err(self.len());
        }
        let base = self.offsets[lo];
        match self.chunks[lo].binary_search_by_key(&seq, |e| e.seq) {
            Ok(local) => Ok(base + local),
            Err(local) => Err(base + local),
        }
    }

    pub(crate) fn iter(&self) -> TimelineIter<'_> {
        let remaining = self.len();
        if remaining == 0 {
            TimelineIter {
                chunks: &self.chunks,
                front_chunk: 0,
                front_idx: 0,
                back_chunk: 0,
                back_idx: 0,
                remaining: 0,
            }
        } else {
            let last_c = self.chunks.len() - 1;
            TimelineIter {
                chunks: &self.chunks,
                front_chunk: 0,
                front_idx: 0,
                back_chunk: last_c,
                back_idx: self.chunks[last_c].len(),
                remaining,
            }
        }
    }

    fn push_chunked_front(&mut self, mut entries: Vec<Arc<Entry>>) {
        if entries.is_empty() {
            return;
        }
        while entries.len() > TIMELINE_COALESCE_CHUNK_MAX {
            let split_at = entries.len() - TIMELINE_COALESCE_CHUNK_MAX;
            let tail = entries.split_off(split_at);
            self.chunks.push_front(Arc::new(tail));
        }
        let coalesce_front = self.chunks.front().is_some_and(|front| {
            front.len().saturating_add(entries.len()) <= TIMELINE_COALESCE_CHUNK_MAX
        });
        if coalesce_front {
            if let Some(front) = self.chunks.front_mut() {
                let mut merged = Vec::with_capacity(entries.len() + front.len());
                merged.extend(entries);
                merged.extend(front.iter().map(Arc::clone));
                *front = Arc::new(merged);
            }
        } else {
            self.chunks.push_front(Arc::new(entries));
        }
    }

    fn push_chunked_back(&mut self, mut entries: Vec<Arc<Entry>>) {
        if entries.is_empty() {
            return;
        }
        let mut iter = entries.drain(..);
        while iter.len() > 0 {
            let take = iter.len().min(TIMELINE_COALESCE_CHUNK_MAX);
            let chunk: Vec<Arc<Entry>> = iter.by_ref().take(take).collect();
            let coalesce_back = self.chunks.back().is_some_and(|back| {
                back.len().saturating_add(chunk.len()) <= TIMELINE_COALESCE_CHUNK_MAX
            });
            if coalesce_back {
                if let Some(back) = self.chunks.back_mut() {
                    if let Some(back_mut) = Arc::get_mut(back) {
                        back_mut.extend(chunk);
                    } else {
                        let mut merged = Vec::with_capacity(back.len() + chunk.len());
                        merged.extend(back.iter().map(Arc::clone));
                        merged.extend(chunk);
                        *back = Arc::new(merged);
                    }
                }
            } else {
                self.chunks.push_back(Arc::new(chunk));
            }
        }
    }

    fn prepend_and_append(
        &mut self,
        mut prepended: Vec<Arc<Entry>>,
        mut appended: Vec<Arc<Entry>>,
    ) {
        if appended.len() >= TIMELINE_MAX_ENTRIES {
            self.chunks.clear();
            let drop_count = appended.len() - TIMELINE_MAX_ENTRIES;
            if drop_count > 0 {
                appended.drain(..drop_count);
            }
            self.push_chunked_back(appended);
            self.rebuild_offsets();
            return;
        }
        let existing_plus_appended = self.len().saturating_add(appended.len());
        if !prepended.is_empty() && existing_plus_appended < TIMELINE_MAX_ENTRIES {
            let room = TIMELINE_MAX_ENTRIES - existing_plus_appended;
            if prepended.len() > room {
                let drop_count = prepended.len() - room;
                prepended.drain(..drop_count);
            }
            self.push_chunked_front(prepended);
        }
        if !appended.is_empty() {
            self.push_chunked_back(appended);
        }
        let mut total: usize = self.chunks.iter().map(|c| c.len()).sum();
        while total > TIMELINE_MAX_ENTRIES {
            let excess = total - TIMELINE_MAX_ENTRIES;
            let Some(front_len) = self.chunks.front().map(|c| c.len()) else {
                break;
            };
            if front_len <= excess {
                self.chunks.pop_front();
                total -= front_len;
            } else {
                if let Some(front) = self.chunks.front_mut() {
                    if let Some(front_mut) = Arc::get_mut(front) {
                        front_mut.drain(..excess);
                    } else {
                        *front = Arc::new(front[excess..].to_vec());
                    }
                }
                total -= excess;
            }
        }
        self.rebuild_offsets();
    }

    fn rebuild_offsets(&mut self) {
        self.offsets.clear();
        self.offsets.reserve(self.chunks.len() + 1);
        let mut acc = 0usize;
        self.offsets.push(0);
        for chunk in &self.chunks {
            acc += chunk.len();
            self.offsets.push(acc);
        }
    }

    fn update_by_seq(&mut self, seq: i64, mut f: impl FnMut(&mut Entry) -> bool) -> bool {
        let Ok(idx) = self.binary_search_by_seq(seq) else {
            return false;
        };
        let c_idx = self
            .offsets
            .partition_point(|&off| off <= idx)
            .saturating_sub(1);
        let Some(&base) = self.offsets.get(c_idx) else {
            return false;
        };
        let Some(local) = idx.checked_sub(base) else {
            return false;
        };
        let Some(chunk_arc) = self.chunks.get_mut(c_idx) else {
            return false;
        };
        let Some(existing) = chunk_arc.get(local) else {
            return false;
        };
        let mut cloned = (**existing).clone();
        if !f(&mut cloned) {
            return false;
        }
        Arc::make_mut(chunk_arc)[local] = Arc::new(cloned);
        true
    }
}

impl std::ops::Index<usize> for Timeline {
    type Output = Arc<Entry>;
    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("timeline index out of bounds")
    }
}

pub(crate) struct TimelineIter<'a> {
    chunks: &'a VecDeque<Arc<Vec<Arc<Entry>>>>,
    front_chunk: usize,
    front_idx: usize,
    back_chunk: usize,
    back_idx: usize,
    remaining: usize,
}

impl<'a> Iterator for TimelineIter<'a> {
    type Item = &'a Arc<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let item = &self.chunks[self.front_chunk][self.front_idx];
        self.remaining -= 1;
        self.front_idx += 1;
        if self.remaining > 0 && self.front_idx >= self.chunks[self.front_chunk].len() {
            self.front_chunk += 1;
            self.front_idx = 0;
        }
        Some(item)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl DoubleEndedIterator for TimelineIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        if self.back_idx == 0 {
            self.back_chunk -= 1;
            self.back_idx = self.chunks[self.back_chunk].len();
        }
        self.back_idx -= 1;
        self.remaining -= 1;
        Some(&self.chunks[self.back_chunk][self.back_idx])
    }
}

impl ExactSizeIterator for TimelineIter<'_> {
    fn len(&self) -> usize {
        self.remaining
    }
}

/// A node on the Stage graph. Every link in the model resolves to one of these.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) enum Node {
    Persona(String),
    Work(String),
    /// Exact delivery edition, `delivery:<id>@<revision>`.
    Delivery(String),
    /// Exact outcome edition, `outcome:<id>@<revision>`.
    Outcome(String),
    /// The workspace operator (briefs, replies, requests).
    User,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NowState {
    /// A model call is in flight (possibly streaming a reply draft).
    Thinking,
    /// A tool or background job is running.
    Acting,
    /// An outbox tool effect or interrupted model call has an uncertain outcome.
    Uncertain,
    /// Scheduled by the runner but not yet in a call.
    Ready,
    /// Chose to wait; see `waiting_on`.
    Waiting,
    /// A control (global, admission, persona or work) holds scheduling.
    Paused,
    /// A control explicitly canceled scheduling.
    Canceled,
    Invited,
    /// Declined the invitation to join this work.
    Declined,
    /// Voluntarily departed from this work.
    Departed,
    Stopped,
    /// Nothing open, ended or left.
    Idle,
    /// Permanently retired persona (historical record preserved; cannot be invited or scheduled).
    Retired,
}

impl NowState {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Thinking => "Thinking",
            Self::Acting => "Acting",
            Self::Uncertain => "Uncertain",
            Self::Ready => "Ready",
            Self::Waiting => "Waiting",
            Self::Paused => "Paused",
            Self::Canceled => "Canceled",
            Self::Invited => "Invited",
            Self::Declined => "Declined",
            Self::Departed => "Departed",
            Self::Stopped => "Stopped",
            Self::Idle => "Idle",
            Self::Retired => "Retired",
        }
    }
    pub(crate) fn icon(self) -> &'static str {
        match self {
            Self::Thinking | Self::Acting | Self::Ready => "●",
            Self::Uncertain => "!",
            Self::Waiting | Self::Invited => "◐",
            Self::Paused => "||",
            Self::Canceled => "×",
            Self::Retired => "·",
            Self::Declined | Self::Departed | Self::Stopped | Self::Idle => "○",
        }
    }
    pub(crate) fn tooltip(self) -> Option<&'static str> {
        match self {
            Self::Retired => {
                Some("Retired — historical record preserved; cannot be invited or scheduled")
            }
            Self::Idle => {
                Some("Quiet in the studio hallway — not invited to an open work yet; invite voluntarily anytime")
            }
            _ => None,
        }
    }
    pub(crate) fn is_live(self) -> bool {
        matches!(self, Self::Thinking | Self::Acting)
    }
}

/// Bidirectional communication summary with one peer persona.
#[derive(Clone, Debug)]
pub(crate) struct PeerLink {
    pub peer: String,
    pub count: u32,
    pub last_seq: i64,
    pub last_snippet: Option<String>,
    pub sent_count: u32,
    pub recv_count: u32,
    pub last_outbound: Option<String>,
}

/// One top character drive axis with its contextual shift from baseline.
#[derive(Clone, Debug)]
pub(crate) struct DriveChip {
    pub id: String,
    pub label: String,
    pub value: f32,
    pub delta: f32,
}

/// Projected delegated workcell summary with surface and resolved model metadata.
#[derive(Clone, Debug, Default)]
pub struct WorkcellSummary {
    pub task_id: String,
    pub work: String,
    pub actor: String,
    pub surface: String,
    pub execution_surface: Option<String>,
    pub execution_transport: Option<String>,
    pub failover_reason: Option<String>,
    pub surface_label: String,
    pub status: String,
    pub model_id: Option<String>,
    pub model_name: Option<String>,
    pub brief_title: Option<String>,
    pub is_active: bool,
    pub updated: i64,
}

fn workcell_did_failover(
    requested_surface: &str,
    execution_surface: Option<&str>,
    execution_transport: Option<&str>,
) -> bool {
    if execution_transport
        .map(str::trim)
        .is_some_and(|t| t.eq_ignore_ascii_case("cli_acp_failover"))
    {
        return true;
    }
    execution_surface
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|exec| !exec.eq_ignore_ascii_case(requested_surface.trim()))
}

fn compute_workcell_surface_label(
    requested_surface: &str,
    execution_surface: Option<&str>,
    execution_transport: Option<&str>,
) -> String {
    let exec_surf = execution_surface
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(requested_surface);
    if workcell_did_failover(requested_surface, execution_surface, execution_transport) {
        return format!(
            "Fallback → {}",
            ai_personas::protocol::acp::workcell_surface_label(exec_surf, false)
        );
    }
    let base = ai_personas::protocol::acp::workcell_surface_label(exec_surf, true);
    match execution_transport
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("chrome_extension") => format!("{base} (Chrome Ext)"),
        Some("chrome_cdp") => format!("{base} (Chrome CDP)"),
        _ => base,
    }
}

impl WorkcellSummary {
    pub fn effective_execution_surface(&self) -> &str {
        self.execution_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.surface.as_str())
    }

    pub fn did_failover(&self) -> bool {
        workcell_did_failover(
            &self.surface,
            self.execution_surface.as_deref(),
            self.execution_transport.as_deref(),
        )
    }

    pub fn display_model(&self) -> Option<&str> {
        self.model_name
            .as_deref()
            .or(self.model_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn badge_label(&self) -> String {
        match self.display_model() {
            Some(m) => format!(
                "{} · {}",
                self.surface_label,
                crate::desktop::design::short_model_badge(m)
            ),
            None => self.surface_label.clone(),
        }
    }
}

/// What one persona is doing right now, and why.
#[derive(Clone, Debug)]
pub(crate) struct PersonaNow {
    pub id: String,
    pub label: String,
    pub epoch: u64,
    /// Provider model id (e.g. `gpt-6.1-sol`), empty when unknown.
    pub model: String,
    /// Human-readable provider transport route (e.g. `"Local LLM"`, `"OpenRouter API key"`), empty when unknown.
    pub provider_route: String,
    /// Resolved model id for the active invocation (falling back to configured persona model).
    pub active_call_model: Option<String>,
    /// Active delegated workcell summary for this persona (independent of direct call/effect).
    pub active_workcell: Option<WorkcellSummary>,
    /// Most recent completed/failed delegated workcell for this persona in the active work.
    pub recent_workcell: Option<WorkcellSummary>,
    pub state: NowState,
    /// One line, present tense: the streaming draft tail, the tool, the intent or wait.
    pub doing: String,
    /// The work `doing` refers to.
    pub work: Option<String>,
    /// The persona's own stated reason for waiting.
    pub waiting_on: Option<String>,
    /// Active pause reason (runtime failure summary or operator hold reason) when paused.
    pub pause_reason: Option<String>,
    /// Unix timestamp when the active pause control was updated (failure or hold time).
    pub paused_at: Option<i64>,
    /// Number of consecutive `decision_rejected` events since the last accepted turn or operator intervention.
    pub consecutive_rejections: u32,
    /// Sequence number of the latest consecutive `decision_rejected` event.
    pub last_rejection_seq: Option<i64>,
    /// Reason from the latest consecutive `decision_rejected` event.
    pub last_rejection_reason: Option<String>,
    /// First remaining item from its last self-judgment.
    pub next_step: Option<String>,
    /// Full remaining list from its last self-judgment.
    pub remaining: Vec<String>,
    /// Live reply draft from the in-flight call (clipped tail, plain text).
    pub draft: Option<String>,
    /// Full live incoming reply draft text (preserving paragraph breaks).
    pub live_draft: Option<String>,
    /// Live inner reasoning trace tail (up to ~600 chars), preserved after JSON/reply streaming starts.
    pub live_reasoning: Option<String>,
    /// Live public reply draft text from `progress.reply_draft` (preserving paragraph breaks).
    pub live_reply: Option<String>,
    /// Streaming peer message / invitation / response text (up to ~600 chars).
    pub live_peer_text: Option<String>,
    /// Active peer target persona ID from in-flight `peer.message` / `peer.invite`.
    pub live_peer_target: Option<String>,
    /// Coarse live preview category (`Thinking`, `PeerMessage`, `ToolPlan`, `Decision`).
    pub live_kind: Option<LivePreviewKind>,
    /// Whether the live reply draft shows only the latest 4 KB tail (head truncated).
    pub draft_truncated: bool,
    /// Active call or effect identifier (used to track real-time byte velocity).
    pub call_id: Option<String>,
    /// Active execution stage (`"ordinary"`, `"tool"`, `"probe"`, `"uncertain"`, `"preparing"`, or `""`).
    pub call_stage: String,
    /// Live cumulative bytes streamed for the active dispatched call.
    pub stream_bytes: u64,
    /// Unix timestamp of the last observed byte arrival for the active stream.
    pub stream_observed_at: Option<i64>,
    /// Unix timestamp when the active call or tool began (for live `mm:ss` timer).
    pub call_started_at: Option<i64>,
    /// Tool or program in flight.
    pub tool: Option<String>,
    /// Target file path, command, or resource for the active tool effect.
    pub tool_target: Option<String>,
    /// `true` when the active tool effect is queued (`outbox.state == "pending"`).
    pub tool_queued: bool,
    /// Rich human-readable detail for the active live phase (e.g. `"Assessing decision"`,
    /// `"Running workspace.write · inverter.kicad_pcb"`, `"Streaming response"`).
    pub active_phase_detail: Option<String>,
    /// Last 3 non-bookkeeping tool names executed by this persona (oldest → newest).
    pub recent_tools: Vec<String>,
    /// Owned open outcome reference this persona is most actively advancing.
    pub active_outcome_id: Option<String>,
    /// Runner worker, active call or active tool right now.
    pub live: bool,
    /// Latest turn count on the active (or most recent) participation.
    pub turn: u64,
    /// Open works this persona has accepted, most recent first.
    pub works: Vec<String>,
    /// Outcome editions this persona owns.
    pub outcomes: Vec<String>,
    /// Delivery editions this persona owns, newest first.
    pub deliveries: Vec<String>,
    /// Direct peer links, strongest / most recent first.
    pub peers: Vec<PeerLink>,
    /// Authentic character stance, contextual appraisal, commitment, or voice
    /// (runtime bookkeeping strings filtered out).
    pub stance: Option<String>,
    /// Top salient character inclination axes (drives, primary restraint, and contextual shifts).
    pub top_drives: Vec<DriveChip>,
    /// Contextual modeled affect `[valence, arousal, dominance]`.
    pub vad: Option<[f32; 3]>,
    /// Per-channel observed affect `[valence, arousal, dominance]` preserving partial 1–2 channel
    /// appraisals and distinguishing checked neutral (`Some(0.0)`) from unobserved (`None`).
    pub vad_channels: Option<[Option<f32>; 3]>,
    /// Open development question count for this persona.
    pub open_dev_questions: usize,
    /// Recorded Homeostasis RFC count targeting this persona.
    pub homeostasis_rfc_count: usize,
    /// Compact live maturity / proof cue (e.g. `"R5 · Craft Evidenced"`, `"Regressed"`).
    pub proof_badge: Option<String>,
    /// Whether the active epoch's proof state is regressed / failed.
    pub proof_regressed: bool,
    /// 12-axis live radar points `(short_label, value)` in contract order.
    pub radar_live: Vec<(String, f32)>,
    /// 12-axis baseline radar points `(short_label, value)` in contract order.
    pub radar_base: Vec<(String, f32)>,
    /// `"Contextual"`, `"Baseline"`, or `"Pending"`.
    pub eval_basis: String,
    /// Unix timestamp of the latest event this persona authored.
    pub last_created: Option<i64>,
    /// Summary of that event.
    pub last_line: Option<String>,
    /// Precomputed optical-astrolabe sigil specification (built off-thread).
    pub sigil: design::PersonaSigilSpec,
    /// Precomputed OKLCH persona identity color (built off-thread).
    pub color: egui::Color32,
}

/// One authored outcome edition and its ownership posture.
#[derive(Clone, Debug)]
pub(crate) struct OutcomeNode {
    /// `outcome:<id>@<revision>`.
    pub reference: String,
    pub id: String,
    pub work: String,
    pub owner: String,
    pub short_title: String,
    pub description: String,
    pub state: String,
    pub ownership_state: String,
    pub remaining: Vec<String>,
    pub artifacts: usize,
}

/// Standing summary of one current agreement edition attached to a work.
#[derive(Clone, Debug)]
pub(crate) struct AgreementSummary {
    pub reference: String,
    pub title: String,
    pub scope: String,
    pub author: String,
    pub endorsed: usize,
    pub dissented: usize,
    pub withdrew: usize,
    pub participants: usize,
    pub current_brief: bool,
    pub status: ai_personas::neural::agreements::Status,
    /// Latest recorded position per persona (`(persona_id, "endorse" | "dissent" | "withdraw")`).
    pub member_positions: Vec<(String, String)>,
}

impl AgreementSummary {
    pub(crate) fn is_withdrawn(&self) -> bool {
        self.status == ai_personas::neural::agreements::Status::Withdrawn
    }
    pub(crate) fn is_active(&self) -> bool {
        self.current_brief && !self.is_withdrawn()
    }
    pub(crate) fn has_consensus(&self) -> bool {
        self.status == ai_personas::neural::agreements::Status::Consensus
    }
    pub(crate) fn has_quorum(&self) -> bool {
        matches!(
            self.status,
            ai_personas::neural::agreements::Status::Consensus
                | ai_personas::neural::agreements::Status::Quorum
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorkNode {
    pub id: String,
    /// `"task"` or `"social"` (Evening Tea).
    pub kind: String,
    /// Stable short title derived from the brief (≤ 72 chars).
    pub title: String,
    /// Full original need.
    pub need: String,
    /// `open` or `dissolved`.
    pub phase: String,
    /// Exact brief edition, `work:<id>@<revision>`.
    pub brief: String,
    pub members: Vec<String>,
    /// Personas invited to this work who have not yet accepted, declined, departed, or closed.
    pub invited_members: Vec<String>,
    /// Personas who declined this work (`(persona_id, decline_reason)`).
    pub declined_members: Vec<(String, String)>,
    /// Count of `message` / `reply` / `invitation_response` dialogue events in this work.
    pub social_exchange_count: usize,
    /// Latest peer `message` or `reply` in this work (`(from_label, to_label, preview)`).
    pub latest_social_exchange: Option<(String, String, String)>,
    /// Outcome editions for this work.
    pub outcomes: Vec<String>,
    /// Delivery editions for this work, newest first.
    pub deliveries: Vec<String>,
    /// Standing head agreements for this work, current brief first.
    pub agreements: Vec<AgreementSummary>,
    /// Active and recent delegated workcell tasks attached to this work.
    pub delegated_tasks: Vec<WorkcellSummary>,
    pub deliveries_verified: usize,
    pub deliveries_issues: usize,
    pub deliveries_accepted: usize,
    pub outcomes_complete: usize,
    pub outcomes_active: usize,
    pub outcomes_unowned: usize,
    pub open_requests: usize,
    pub events: usize,
    pub last_seq: Option<i64>,
}

impl WorkNode {
    pub(crate) fn is_open(&self) -> bool {
        self.phase == "open"
    }
    pub(crate) fn is_social(&self) -> bool {
        self.kind == "social"
    }
}

/// One resolved artifact inside a delivery package.
#[derive(Clone, Debug)]
pub(crate) struct DeliveryArtifact {
    pub reference: String,
    pub name: String,
    pub path: String,
    pub badge: &'static str,
    pub color: [u8; 3],
    pub size: Option<u64>,
    pub media: String,
    pub revision: Option<u64>,
    pub blob: Option<String>,
}

/// Deterministic report-first ranking for a delivery's artifacts so 1-click
/// readers land on the primary human-readable report rather than logs or
/// auxiliary files.
pub(crate) fn primary_report_artifact_index(artifacts: &[DeliveryArtifact]) -> usize {
    if artifacts.len() <= 1 {
        return 0;
    }

    const MASTER_REPORT_KEYWORDS: [&str; 5] = [
        "shortlist",
        "consolidated",
        "executive",
        "brief",
        "verdict",
    ];
    const REPORT_KEYWORDS: [&str; 13] = [
        "shortlist",
        "consolidated",
        "executive",
        "brief",
        "verdict",
        "report",
        "summary",
        "synthesis",
        "readme",
        "final",
        "delivery",
        "findings",
        "analysis",
    ];

    artifacts
        .iter()
        .enumerate()
        .min_by_key(|&(idx, art)| {
            let raw_name = if !art.name.trim().is_empty() {
                art.name.trim()
            } else {
                art.path
                    .trim()
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(art.reference.as_str())
            };
            let lower_name = raw_name.to_ascii_lowercase();
            let ext = lower_name
                .rsplit_once('.')
                .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
                .map(|(_, ext)| ext)
                .unwrap_or("");
            let media = art
                .media
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();

            let tier: u8 = match ext {
                "log" | "tmp" | "bak" => 9,
                "md" | "markdown" | "mdx" | "mdown" | "mkd" | "mkdn" => 0,
                "html" | "htm" | "pdf" | "docx" | "odt" | "epub" | "ipynb" => 1,
                "xlsx" | "xls" | "ods" | "csv" | "tsv" | "svg" | "png" | "jpg" | "jpeg"
                | "webp" | "mermaid" | "mmd" | "dot" => 2,
                "py" | "rs" | "ts" | "tsx" | "js" | "jsx" | "lean" | "json" | "toml" | "yaml"
                | "yml" | "sql" | "txt" | "sh" => 3,
                "zip" | "tar" | "gz" => 4,
                _ => {
                    if media == "text/markdown" || media == "text/x-markdown" {
                        0
                    } else if matches!(media.as_str(), "text/html" | "application/pdf") {
                        1
                    } else if matches!(
                        media.as_str(),
                        "text/csv" | "text/tab-separated-values" | "image/svg+xml"
                    ) || media.starts_with("image/")
                    {
                        2
                    } else if media == "application/json" || media.starts_with("text/") {
                        3
                    } else {
                        4
                    }
                }
            };

            let is_empty = art.size == Some(0);
            let keyword_rank: u8 = if tier <= 1 {
                if MASTER_REPORT_KEYWORDS
                    .iter()
                    .any(|kw| lower_name.contains(kw))
                {
                    0
                } else if REPORT_KEYWORDS.iter().any(|kw| lower_name.contains(kw)) {
                    1
                } else {
                    2
                }
            } else {
                2
            };
            let bytes = art.size.unwrap_or(0);

            (
                tier,
                is_empty,
                keyword_rank,
                std::cmp::Reverse(bytes),
                idx,
            )
        })
        .map_or(0, |(idx, _)| idx)
}

/// One receiving verification run recorded against a delivery edition.
#[derive(Clone, Debug)]
pub(crate) struct DeliveryCheck {
    pub seq: i64,
    pub passed: bool,
    pub purpose: String,
    pub program: String,
}

#[derive(Clone, Debug)]
pub(crate) struct DeliveryNode {
    /// `delivery:<id>@<revision>`.
    pub reference: String,
    pub work: String,
    pub owner: String,
    pub title: String,
    /// `partial`, `complete`, `claimed_complete`, …
    pub scope: String,
    pub supported_use: String,
    pub mandate: String,
    pub artifacts: Vec<DeliveryArtifact>,
    pub remaining: Vec<String>,
    /// Operator verdict: `Some(true)` accepted, `Some(false)` returned.
    pub accepted: Option<bool>,
    /// Any operator review decision recorded.
    pub reviewed: bool,
    pub checks: usize,
    pub checks_passed: usize,
    pub checks_failed: usize,
    pub checks_list: Vec<DeliveryCheck>,
    pub peer_supported: usize,
    pub peer_concern: usize,
    pub peer_inconclusive: usize,
    /// Individual independent peer review findings (`(reviewer_id, verdict, criterion, finding)`).
    pub peer_review_items: Vec<(String, String, String, String)>,
    pub issued_seq: Option<i64>,
    pub issued_created: Option<i64>,
}

impl DeliveryNode {
    pub(crate) fn has_issue(&self) -> bool {
        self.checks_failed > 0 || self.accepted == Some(false)
    }

    pub(crate) fn is_unreviewed(&self) -> bool {
        !self.reviewed && self.accepted.is_none()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Edge {
    pub from: Node,
    pub to: Node,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum NeedKind {
    /// Open human request addressed to the operator.
    Request,
    /// A scheduling control is not running.
    Paused,
    /// An outbox tool effect or interrupted model call has an uncertain outcome.
    UncertainEffect,
    /// Persona is stuck in consecutive rejected decisions.
    RejectionLoop { seq: Option<i64>, count: u32 },
    /// An unfinished outcome was released with no owner.
    UnownedOutcome,
    /// Delivery edition without an operator review.
    Review,
}

impl NeedKind {
    fn sort_rank(self) -> u8 {
        match self {
            Self::Request => 0,
            Self::Paused => 1,
            Self::UncertainEffect => 2,
            Self::RejectionLoop { .. } => 3,
            Self::UnownedOutcome => 4,
            Self::Review => 5,
        }
    }
}

/// Something only the operator can unblock.
#[derive(Clone, Debug)]
pub(crate) struct Need {
    pub kind: NeedKind,
    /// True for requests, paused controls, and complete deliveries awaiting review.
    pub urgent: bool,
    /// `human_request:<id>@<rev>`, control scope, or delivery edition.
    pub reference: String,
    pub work: Option<String>,
    pub persona: Option<String>,
    pub title: String,
    pub detail: String,
    pub seq: Option<i64>,
    /// Full untruncated `body["action"]` instructions for `NeedKind::Request`.
    pub action_instructions: Option<String>,
    /// Full untruncated `body["return_requested"]` feedback criteria for `NeedKind::Request`.
    pub return_requested: Option<String>,
    /// Human-readable request state (`"Open"`, `"Claimed"`, etc.) for `NeedKind::Request`.
    pub request_state: Option<String>,
    /// Operator who claimed this human request, if any.
    pub claimed_by: Option<String>,
    /// Revision number of the `human_request` record.
    pub request_revision: Option<i64>,
    /// Resolved artifact attachments for `NeedKind::Request`.
    pub request_artifacts: Vec<DeliveryArtifact>,
    /// Linked delivery handle (`field_packet.delivery` or first entry in `deliveries`).
    pub linked_delivery: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Dialogue,
    Delivery,
    Tool,
    Outcome,
    Agreement,
    System,
}

/// One unified timeline row with resolved links.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub seq: i64,
    pub created: i64,
    pub work: String,
    pub actor: String,
    pub target: String,
    pub kind: String,
    pub kind_group: EntryKind,
    /// Plain one-line summary (≤ 200 chars).
    pub summary: String,
    /// Paragraph-preserving body text (≤ 1800 chars).
    pub full_text: String,
    /// Delivery editions, outcomes, and personas this event points at.
    pub links: Vec<Node>,
    /// Workspace or asset path produced/touched by a tool result, if any.
    pub file_path: Option<String>,
    /// Immutable asset or object handle (`asset:...` or `object:...`) for live linking.
    pub file_reference: Option<String>,
    /// True for internal `persona.*` bookkeeping tool results.
    quiet_tool: bool,
}

impl Entry {
    pub(crate) fn touches(&self, node: &Node) -> bool {
        match node {
            Node::Persona(id) => self.actor == *id || self.target == *id || self.links.contains(node),
            Node::Work(id) => self.work == *id,
            Node::Delivery(_) => self.links.contains(node),
            Node::Outcome(r) => {
                self.links.contains(node)
                    || self.summary.contains(r.as_str())
                    || (!self.links.is_empty()
                        && r.strip_prefix("outcome:")
                            .and_then(|rest| rest.rsplit_once('@').map(|(id, _)| id))
                            .is_some_and(|oid| {
                                self.links.iter().any(|l| {
                                    matches!(
                                        l,
                                        Node::Outcome(lr)
                                            if lr
                                                .strip_prefix("outcome:")
                                                .and_then(|s| s.strip_prefix(oid))
                                                .is_some_and(|s| s.starts_with('@'))
                                    )
                                })
                            }))
            }
            Node::User => {
                self.actor.eq_ignore_ascii_case("user")
                    || self.target.eq_ignore_ascii_case("user")
                    || self.kind == "user_message"
            }
        }
    }
    /// Model-internal bookkeeping a person rarely wants on the timeline.
    pub(crate) fn is_quiet(&self) -> bool {
        self.kind == "appraisal_selected"
            || self.quiet_tool
            || (self.kind == "tool_result" && self.summary.starts_with("persona."))
    }

    /// True when this entry is a persona reply or direct message addressed to the human operator.
    pub(crate) fn is_human_reply(&self) -> bool {
        !self.actor.is_empty()
            && !self.actor.eq_ignore_ascii_case("user")
            && self.actor != "runtime"
            && (!self.summary.trim().is_empty() || !self.full_text.trim().is_empty())
            && (matches!(self.kind.as_str(), "reply" | "request_reply")
                || (self.kind == "message" && self.target.eq_ignore_ascii_case("user")))
    }
}

/// Ensemble pulse for the top bar.
#[derive(Clone, Debug, Default)]
pub(crate) struct Pulse {
    pub live: usize,
    pub calls: usize,
    pub tools: usize,
    pub uncertain: usize,
    pub waiting: usize,
    pub ready: usize,
    pub stopped: usize,
    pub quiet: usize,
    pub retired: usize,
    pub paused: usize,
    pub control_holds: usize,
    pub runner: bool,
    pub finishing: bool,
}

/// Copy-on-write, `Arc`-shared collection of `Arc<PersonaNow>` so clean personas
/// and clean/closed work projections are reused in O(1) across 15–30 Hz stream ticks
/// without deep-cloning `PersonaNow` structs.
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedPersonas(Arc<Vec<Arc<PersonaNow>>>);

#[derive(Clone, Debug)]
pub(crate) struct SharedPersonasIter<'a>(std::slice::Iter<'a, Arc<PersonaNow>>);

impl<'a> Iterator for SharedPersonasIter<'a> {
    type Item = &'a PersonaNow;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(Arc::as_ref)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl DoubleEndedIterator for SharedPersonasIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(Arc::as_ref)
    }
}

impl ExactSizeIterator for SharedPersonasIter<'_> {
    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl SharedPersonas {
    pub(crate) fn from_arcs(items: Vec<Arc<PersonaNow>>) -> Self {
        Self(Arc::new(items))
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub(crate) fn first(&self) -> Option<&PersonaNow> {
        self.0.first().map(Arc::as_ref)
    }

    #[inline]
    pub(crate) fn get(&self, idx: usize) -> Option<&PersonaNow> {
        self.0.get(idx).map(Arc::as_ref)
    }

    #[inline]
    pub(crate) fn get_arc(&self, idx: usize) -> Option<&Arc<PersonaNow>> {
        self.0.get(idx)
    }

    #[inline]
    pub(crate) fn iter(&self) -> SharedPersonasIter<'_> {
        SharedPersonasIter(self.0.iter())
    }

    #[allow(dead_code)]
    pub(crate) fn push(&mut self, person: PersonaNow) {
        Arc::make_mut(&mut self.0).push(Arc::new(person));
    }

    #[cfg(test)]
    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl From<Vec<PersonaNow>> for SharedPersonas {
    fn from(items: Vec<PersonaNow>) -> Self {
        Self(Arc::new(items.into_iter().map(Arc::new).collect()))
    }
}

impl FromIterator<PersonaNow> for SharedPersonas {
    fn from_iter<I: IntoIterator<Item = PersonaNow>>(iter: I) -> Self {
        Self(Arc::new(iter.into_iter().map(Arc::new).collect()))
    }
}

impl std::ops::Index<usize> for SharedPersonas {
    type Output = PersonaNow;

    #[inline]
    fn index(&self, idx: usize) -> &Self::Output {
        self.0[idx].as_ref()
    }
}

impl std::ops::IndexMut<usize> for SharedPersonas {
    #[inline]
    fn index_mut(&mut self, idx: usize) -> &mut Self::Output {
        Arc::make_mut(&mut Arc::make_mut(&mut self.0)[idx])
    }
}

impl<'a> IntoIterator for &'a SharedPersonas {
    type Item = &'a PersonaNow;
    type IntoIter = SharedPersonasIter<'a>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StageModel {
    /// Bumps ONLY when new events are appended or prepended to `timeline`.
    pub timeline_generation: u64,
    /// Bumps ONLY when a fresh DB snapshot is ingested.
    pub records_generation: u64,
    pub hydration: HydrationState,
    pub personas: SharedPersonas,
    /// Strictly work-scoped `PersonaNow` projections keyed by `work_id` (ordered like `personas`),
    /// preventing cross-work bleed when the Stage is scoped to a single work.
    pub personas_by_work: BTreeMap<String, SharedPersonas>,
    /// Open works first, then most recent activity.
    pub works: SharedVec<WorkNode>,
    /// Authored outcome editions.
    pub outcomes: SharedVec<OutcomeNode>,
    /// Newest first.
    pub deliveries: SharedVec<DeliveryNode>,
    pub edges: SharedVec<Edge>,
    pub needs: SharedVec<Need>,
    pub unreviewed_partial_count: usize,
    /// Whole workspace timeline, oldest first.
    pub timeline: Arc<Timeline>,
    /// Seqs of newest 6 non-quiet `EntryKind::Dialogue` entries (newest first).
    pub recent_dialogue: Arc<Vec<i64>>,
    /// Seqs of newest 6 non-quiet `EntryKind::Dialogue` entries per work (newest first).
    pub recent_dialogue_by_work: Arc<BTreeMap<String, Vec<i64>>>,
    /// Seqs of newest 8 persona replies/messages addressed directly to the human (newest first).
    pub recent_human_replies: Arc<Vec<i64>>,
    /// Seqs of newest 8 persona replies/messages addressed directly to the human per work (newest first).
    pub recent_human_replies_by_work: Arc<BTreeMap<String, Vec<i64>>>,
    /// Seqs of newest 32 non-quiet entries touching each persona (newest first).
    pub recent_by_persona: Arc<BTreeMap<String, Vec<i64>>>,
    /// Seqs of newest 32 non-quiet entries per work (newest first).
    pub recent_by_work: Arc<BTreeMap<String, Vec<i64>>>,
    /// Seqs of newest 32 non-quiet entries touching each delivery (newest first).
    pub recent_by_delivery: Arc<BTreeMap<String, Vec<i64>>>,
    /// Seqs of newest 32 non-quiet entries touching each outcome (newest first).
    pub recent_by_outcome: Arc<BTreeMap<String, Vec<i64>>>,
    pub pulse: Pulse,
    /// Active workspace connection route label when unanimous or primary (e.g. `"Local LLM"`).
    pub workspace_route_label: Option<String>,
    /// All currently active delegated workcells across the workspace.
    pub active_workcells: Vec<WorkcellSummary>,
    persona_idx: BTreeMap<String, usize>,
    persona_work_idx: BTreeMap<String, Arc<BTreeMap<String, usize>>>,
    work_idx: Arc<BTreeMap<String, usize>>,
    outcome_idx: Arc<BTreeMap<String, usize>>,
    delivery_idx: Arc<BTreeMap<String, usize>>,
    need_idx: Arc<BTreeMap<String, usize>>,
}

impl StageModel {
    pub(crate) fn persona(&self, id: &str) -> Option<&PersonaNow> {
        self.persona_idx.get(id).and_then(|&i| self.personas.get(i))
    }
    /// Work-scoped persona projection for `(id, work_id)` with zero cross-work bleed.
    pub(crate) fn persona_in_work(&self, id: &str, work_id: &str) -> Option<&PersonaNow> {
        let idx = *self.persona_work_idx.get(work_id)?.get(id)?;
        self.personas_by_work.get(work_id)?.get(idx)
    }
    /// Persona projection scoped to `scope_work` when set (falling back to workspace-level
    /// if the persona is not in that work), or workspace-level when `None`.
    pub(crate) fn persona_for_scope(
        &self,
        id: &str,
        scope_work: Option<&str>,
    ) -> Option<&PersonaNow> {
        match scope_work {
            Some(wid) => self.persona_in_work(id, wid).or_else(|| self.persona(id)),
            None => self.persona(id),
        }
    }
    /// Active persona projections for `scope_work` (strictly work-scoped when `Some`,
    /// workspace-wide when `None`).
    pub(crate) fn personas_for_scope(&self, scope_work: Option<&str>) -> Vec<&PersonaNow> {
        match scope_work {
            None => self.personas.iter().collect(),
            Some(wid) => {
                let Some(list) = self.personas_by_work.get(wid) else {
                    return Vec::new();
                };
                let is_open = self.work(wid).is_some_and(WorkNode::is_open);
                list.iter()
                    .filter(|person| {
                        if person.state.is_live() || !person.deliveries.is_empty() {
                            return true;
                        }
                        if is_open {
                            !matches!(person.state, NowState::Declined | NowState::Departed)
                        } else {
                            person.state != NowState::Declined
                        }
                    })
                    .collect()
            }
        }
    }
    /// Ensemble pulse strictly scoped to `scope_work` (consistent across topbar, overview, cards).
    pub(crate) fn pulse_for_scope(&self, scope_work: Option<&str>) -> Pulse {
        let Some(wid) = scope_work else {
            return self.pulse.clone();
        };
        let scoped = self.personas_for_scope(Some(wid));
        let mut pulse = Pulse {
            runner: self.pulse.runner,
            finishing: self.pulse.finishing,
            ..Default::default()
        };
        let mut paused_personas = 0usize;
        for p in &scoped {
            match p.state {
                NowState::Thinking => pulse.calls += 1,
                NowState::Acting => pulse.tools += 1,
                NowState::Uncertain => pulse.uncertain += 1,
                NowState::Waiting => pulse.waiting += 1,
                NowState::Ready | NowState::Invited => pulse.ready += 1,
                NowState::Stopped => pulse.stopped += 1,
                NowState::Retired => pulse.retired += 1,
                NowState::Paused | NowState::Canceled => paused_personas += 1,
                NowState::Declined | NowState::Departed | NowState::Idle => pulse.quiet += 1,
            }
            pulse.live += usize::from(p.live);
        }
        let scoped_ids: BTreeSet<&str> = scoped.iter().map(|p| p.id.as_str()).collect();
        pulse.control_holds = self
            .needs
            .iter()
            .filter(|n| {
                n.kind == NeedKind::Paused
                    && (n.reference == "global"
                        || n.reference == "admission"
                        || n.work.as_deref() == Some(wid)
                        || n.persona
                            .as_deref()
                            .is_some_and(|pid| scoped_ids.contains(pid)))
            })
            .count();
        let active_scope_hold = self.work(wid).is_some_and(WorkNode::is_open)
            && self.needs.iter().any(|n| {
                n.kind == NeedKind::Paused
                    && (n.reference == "global"
                        || n.reference == "admission"
                        || n.work.as_deref() == Some(wid))
            });
        pulse.paused = if paused_personas > 0 {
            paused_personas
        } else {
            usize::from(active_scope_hold)
        };
        pulse
    }
    pub(crate) fn work(&self, id: &str) -> Option<&WorkNode> {
        self.work_idx.get(id).and_then(|&i| self.works.get(i))
    }
    pub(crate) fn outcome(&self, reference: &str) -> Option<&OutcomeNode> {
        self.outcome_idx.get(reference).and_then(|&i| self.outcomes.get(i))
    }
    pub(crate) fn delivery(&self, reference: &str) -> Option<&DeliveryNode> {
        self.delivery_idx.get(reference).and_then(|&i| self.deliveries.get(i))
    }
    pub(crate) fn entry(&self, seq: i64) -> Option<&Entry> {
        self.timeline
            .binary_search_by_seq(seq)
            .ok()
            .map(|i| self.timeline[i].as_ref())
    }
    pub(crate) fn need(&self, reference: &str) -> Option<&Need> {
        self.need_idx.get(reference).and_then(|&i| self.needs.get(i))
    }
    pub(crate) fn label<'a>(&'a self, id: &'a str) -> &'a str {
        match id {
            "user" | "User" => "You",
            "*" => "Everyone",
            _ => self.persona(id).map_or(id, |p| p.label.as_str()),
        }
    }
    pub(crate) fn work_title<'a>(&'a self, id: &'a str) -> &'a str {
        self.work(id).map_or(id, |w| w.title.as_str())
    }
    /// Nodes one hop from `node`, plus each connected work/persona/outcome's
    /// related deliveries and outcomes, so a focus lights up its whole strand.
    pub(crate) fn neighbors(&self, node: &Node) -> BTreeSet<Node> {
        let mut out = BTreeSet::new();
        out.insert(node.clone());
        for e in &self.edges {
            if e.from == *node {
                out.insert(e.to.clone());
            } else if e.to == *node {
                out.insert(e.from.clone());
            }
        }
        match node {
            Node::Work(w) => {
                if let Some(work) = self.work(w) {
                    out.extend(work.deliveries.iter().cloned().map(Node::Delivery));
                    out.extend(work.outcomes.iter().cloned().map(Node::Outcome));
                }
            }
            Node::Persona(id) => {
                if let Some(person) = self.persona(id) {
                    out.extend(person.outcomes.iter().cloned().map(Node::Outcome));
                }
            }
            Node::Delivery(r) => {
                if let Some(d) = self.delivery(r) {
                    for o in &self.outcomes {
                        if o.work == d.work && !d.owner.is_empty() && o.owner == d.owner {
                            out.insert(Node::Outcome(o.reference.clone()));
                        }
                    }
                }
            }
            Node::Outcome(r) => {
                if let Some(o) = self.outcome(r) {
                    if !o.owner.is_empty() {
                        out.insert(Node::Persona(o.owner.clone()));
                    }
                    if !o.work.is_empty() {
                        out.insert(Node::Work(o.work.clone()));
                    }
                    for d in &self.deliveries {
                        if d.work == o.work && (o.owner.is_empty() || d.owner == o.owner) {
                            out.insert(Node::Delivery(d.reference.clone()));
                        }
                    }
                }
            }
            Node::User => {}
        }
        out
    }
    /// Timeline rows touching `node`, newest first.
    pub(crate) fn timeline_for<'a>(&'a self, node: &'a Node) -> impl Iterator<Item = &'a Entry> + 'a {
        self.timeline
            .iter()
            .rev()
            .map(Arc::as_ref)
            .filter(move |e| e.touches(node))
    }
    /// Operator items requiring immediate attention (requests, pauses, complete deliveries).
    pub(crate) fn urgent_needs(&self) -> impl Iterator<Item = &Need> {
        self.needs.iter().filter(|n| n.urgent)
    }
    /// Unreviewed partial deliveries held out of the urgent strip.
    pub(crate) fn unreviewed_partial_count(&self) -> usize {
        self.unreviewed_partial_count
    }
}

/// `delivery:<id>@<rev>` style handle of a status record.
fn handle(record: &Value) -> String {
    let r = &record["reference"];
    format!("{}:{}@{}", s(r, "kind"), s(r, "id"), r["revision"])
}

fn non_empty_str(text: &str) -> Option<&str> {
    let t = text.trim();
    (!t.is_empty()).then_some(t)
}

fn record_handle(record: &Value, body: &Value) -> Option<String> {
    let r = &record["reference"];
    if r.is_object() {
        let kind = s(r, "kind");
        let id = s(r, "id");
        if let Some(rev) = r["revision"].as_i64() {
            if !kind.is_empty() && !id.is_empty() {
                return Some(format!("{kind}:{id}@{rev}"));
            }
        }
    } else if let Some(ref_str) = r.as_str().and_then(non_empty_str) {
        return Some(ref_str.to_owned());
    }
    body["reference"]
        .as_str()
        .and_then(non_empty_str)
        .map(str::to_owned)
}

fn format_package_review_full_text(verdict: &str, criterion: &str, detail: &str) -> String {
    let mut parts = Vec::new();
    let verdict = verdict.trim();
    let criterion = criterion.trim();
    let detail = detail.trim();
    if !verdict.is_empty() || !criterion.is_empty() {
        let head = format!("Review {verdict} · {criterion}");
        parts.push(head.trim_matches([' ', '·']).to_owned());
    }
    if !detail.is_empty() {
        parts.push(detail.to_owned());
    }
    parts.join("\n\n")
}

fn format_social_label(id: &str, people: &[PersonRow]) -> String {
    match id {
        "user" | "User" => "You".to_owned(),
        "*" | "" => "Everyone".to_owned(),
        other => people
            .iter()
            .find(|p| p.id == other)
            .map_or_else(|| other.to_owned(), |p| p.label.clone()),
    }
}

fn format_social_exchange(
    work_kind: &str,
    acc: &WorkSocialAcc,
    people: &[PersonRow],
    asset_names: &BTreeMap<String, String>,
) -> Option<(String, String, String)> {
    let (_, from_id, to_id, explicit_human, preview) = acc.latest.as_ref()?;
    let from = format_social_label(from_id, people);
    let to = if work_kind == "social" {
        if to_id.is_empty() || to_id == "*" || to_id.eq_ignore_ascii_case(from_id) {
            String::new()
        } else if to_id.eq_ignore_ascii_case("user") {
            if *explicit_human {
                format_social_label("user", people)
            } else {
                // Room-wide social reply: emit empty recipient `""` so renderers show
                // `Tea Table` / `Room` / `<From>:` instead of misattributing `→ You`.
                String::new()
            }
        } else {
            format_social_label(to_id, people)
        }
    } else if to_id.is_empty() || to_id == "*" {
        String::new()
    } else {
        format_social_label(to_id, people)
    };
    let clean_preview = sanitize_stage_text_with_assets(preview, 160, Some(asset_names));
    Some((from, to, clean_preview))
}

pub(crate) fn outcome_is_withdrawn(o: &OutcomeNode) -> bool {
    o.state == "withdrawn" || o.ownership_state == "withdrawn"
}

fn outcome_is_complete(o: &OutcomeNode) -> bool {
    !outcome_is_withdrawn(o)
        && (matches!(o.state.as_str(), "complete" | "done" | "claimed_complete")
            || o.ownership_state == "claimed_complete")
}

fn outcome_short_title(description: &str) -> String {
    let line = description
        .lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '*' | '>' | '-' | '`')))
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.is_empty() {
        return "Untitled outcome".into();
    }
    let mut text = line.to_owned();
    if let Some(end) = text
        .char_indices()
        .find(|&(i, c)| {
            i >= 12
                && match c {
                    '?' | '!' | ';' => true,
                    '.' => text[i + 1..].chars().next().is_none_or(char::is_whitespace),
                    _ => false,
                }
        })
        .map(|(i, _)| i)
    {
        text.truncate(end);
    }
    clip(text.trim(), 68)
}

/// Stable short title for a brief: first sentence of the need, without
/// request boilerplate, at most 72 characters on a word boundary.
pub(crate) fn short_title(need: &str, kind: &str) -> String {
    let line = need
        .lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '*' | '>' | '-' | '`')))
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.is_empty() {
        return if kind == "social" {
            "Evening Tea".into()
        } else {
            "Untitled work".into()
        };
    }
    let mut text = line.replace(['*', '`', '_'], "");
    for prefix in [
        "i would like to ",
        "i would like ",
        "i'd like to ",
        "i'd like ",
        "i want to ",
        "i want ",
        "i need to ",
        "i need ",
        "we need to ",
        "we need ",
        "please ",
        "can you ",
        "could you ",
    ] {
        if text.len() > prefix.len()
            && text
                .get(..prefix.len())
                .is_some_and(|h| h.eq_ignore_ascii_case(prefix))
        {
            text = text[prefix.len()..].to_owned();
            break;
        }
    }
    if let Some(end) = text
        .char_indices()
        .find(|&(i, c)| {
            i >= 16
                && match c {
                    '?' | '!' | ';' => true,
                    '.' => text[i + 1..].chars().next().is_none_or(char::is_whitespace),
                    _ => false,
                }
        })
        .map(|(i, _)| i)
    {
        text.truncate(end);
    }
    let mut out = clip(text.trim(), 72);
    if let Some(first) = out.chars().next() {
        let upper = first.to_uppercase().to_string();
        out.replace_range(..first.len_utf8(), &upper);
    }
    out
}

/// Collapse whitespace, drop markdown link targets and clip on a word boundary.
pub(crate) fn clip(text: &str, max: usize) -> String {
    let mut plain = String::with_capacity(text.len().min(max * 2));
    let mut chars = text.chars().peekable();
    let mut space = false;
    while let Some(c) = chars.next() {
        if c == ']' && chars.peek() == Some(&'(') {
            for d in chars.by_ref() {
                if d == ')' {
                    break;
                }
            }
            continue;
        }
        if matches!(c, '[' | '*' | '`' | '#') {
            continue;
        }
        if c.is_whitespace() {
            space = !plain.is_empty();
            continue;
        }
        if space {
            plain.push(' ');
            space = false;
        }
        plain.push(c);
        if plain.len() > max * 4 {
            break;
        }
    }
    if plain.chars().count() <= max {
        return plain;
    }
    let cut: String = plain.chars().take(max).collect();
    let cut = cut
        .rsplit_once(' ')
        .filter(|(a, _)| a.chars().count() > max / 2)
        .map_or(cut.as_str(), |(a, _)| a);
    format!(
        "{}…",
        cut.trim_end_matches([',', ';', ':', '.', '…', '—', '–', '-', ' '])
    )
}

/// Returns `true` when `text` is an internal runtime bookkeeping, control, or
/// reset string rather than authentic persona voice, commitment, or stance.
fn is_runtime_bookkeeping_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "none"
            | "null"
            | "n/a"
            | "na"
            | "no change"
            | "no_change"
            | "ok"
            | "recorded"
            | "retired"
            | "idle"
            | "participating"
            | "ready"
            | "waiting"
            | "paused"
            | "canceled"
            | "stopped"
    ) {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "context reset",
        "reset context",
        "resetting context",
        "reset to baseline",
        "resetting to baseline",
        "reverted to baseline",
        "reverting to baseline",
        "switched to baseline",
        "switching to baseline",
        "using baseline",
        "baseline reset",
        "baseline fallback",
        "baseline appraisal",
        "no contextual appraisal",
        "ui audit",
        "audit inspection",
        "control changed",
        "control_changed",
        "scheduling paused",
        "scheduling canceled",
        "scheduling resumed",
        "paused by operator",
        "paused by runtime",
        "operator hold",
        "operator pause",
        "resume requested",
        "explicit resume",
        "explicit_resume",
        "consider the invitation",
        "consider the new invitation",
        "consider my actual invitation",
        "initializing character",
        "context recovery",
        "output recovery",
        "inference recovery",
        "recovered invocation",
        "runner failure",
        "provider failure",
        "decision rejected",
        "uncertain effect",
        "uncertain model call",
        "uncertain context recovery",
        "uncertain assessment",
        "model switched",
        "model switch",
        "character changed",
        "connection changed",
        "persona.",
    ];
    if PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    const SUBSTRINGS: &[&str] = &[
        "context reset",
        "ui audit inspection",
        "control_changed",
        "control changed",
        "explicit_resume",
        "decision_rejected",
        "runner_failure",
        "provider_failure",
        "uncertain_effect",
        "context_recovery",
        "output_recovery",
        "inference_recovery",
    ];
    SUBSTRINGS.iter().any(|sub| lower.contains(sub))
}

/// Returns `true` when `text` merely states a wait/scheduling posture rather
/// than authentic persona stance or character voice.
fn is_wait_status_text(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    const WAIT_PREFIXES: &[&str] = &[
        "awaiting ",
        "waiting for ",
        "waiting on ",
        "chose to wait",
        "ready to continue",
        "preparing next step",
        "stopped on this work",
        "declined invitation",
        "departed from this work",
        "invited, not yet answered",
        "no open work",
        "quiet in hallway",
        "activity ended",
    ];
    WAIT_PREFIXES.iter().any(|p| lower.starts_with(p))
}

fn authentic_stance_text(text: &str, max_chars: usize) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || is_runtime_bookkeeping_text(trimmed)
        || is_wait_status_text(trimmed)
    {
        return None;
    }
    let clipped = clip(trimmed, max_chars);
    if clipped.is_empty()
        || is_runtime_bookkeeping_text(&clipped)
        || is_wait_status_text(&clipped)
    {
        None
    } else {
        Some(clipped)
    }
}

fn seed_stance_excerpt(seed: &str) -> Option<String> {
    let line = seed
        .lines()
        .map(|l| {
            l.trim_matches(|c: char| {
                c.is_whitespace() || matches!(c, '#' | '*' | '>' | '-' | '`')
            })
        })
        .find(|l| !l.is_empty())?;
    let mut text = line.to_owned();
    if let Some(end) = text
        .char_indices()
        .find(|&(i, c)| {
            i >= 24
                && match c {
                    '?' | '!' | ';' => true,
                    '.' => text[i + 1..].chars().next().is_none_or(char::is_whitespace),
                    _ => false,
                }
        })
        .map(|(i, c)| if c == ';' { i } else { i + c.len_utf8() })
    {
        text.truncate(end);
    }
    authentic_stance_text(&text, 200)
}

fn is_internal_bookkeeping_event_kind(kind: &str) -> bool {
    matches!(
        kind,
        "appraisal_selected"
            | "model_changed"
            | "control_changed"
            | "explicit_resume"
            | "decision_rejected"
            | "provider_failure"
            | "runner_failure"
            | "inference_recovery_scheduled"
            | "context_recovery_scheduled"
            | "output_recovery_scheduled"
            | "recovered_invocation"
            | "uncertain_effect"
            | "character_input_unverified"
            | "workspace_connection_changed"
    )
}

/// Preserve paragraph breaks up to `max` characters on a word boundary.
fn clip_paragraphs(text: &str, max: usize) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len().min(max + 8));
    let mut blank_run = 0usize;
    let mut chars_written = 0usize;
    let mut truncated = false;
    for raw_line in normalized.split('\n') {
        let line = raw_line.trim_end();
        if line.trim().is_empty() {
            if !out.is_empty() && blank_run == 0 {
                if chars_written + 1 > max {
                    truncated = true;
                    break;
                }
                out.push('\n');
                chars_written += 1;
                blank_run = 1;
            }
            continue;
        }
        if !out.is_empty() {
            if chars_written + 1 > max {
                truncated = true;
                break;
            }
            out.push('\n');
            chars_written += 1;
        }
        blank_run = 0;
        let line_chars = line.chars().count();
        if chars_written + line_chars <= max {
            out.push_str(line);
            chars_written += line_chars;
        } else {
            let room = max.saturating_sub(chars_written);
            let cut: String = line.chars().take(room).collect();
            let cut = cut
                .rsplit_once(' ')
                .filter(|(a, _)| a.chars().count() > room / 2)
                .map_or(cut.as_str(), |(a, _)| a);
            out.push_str(cut.trim_end_matches([',', ';', ':', '.', '…', '—', '–', '-', ' ']));
            truncated = true;
            break;
        }
    }
    let trimmed = out.trim_end();
    if truncated {
        format!(
            "{}…",
            trimmed.trim_end_matches([',', ';', ':', '.', '…', '—', '–', '-', ' '])
        )
    } else {
        trimmed.to_owned()
    }
}

fn tail(text: &str, max: usize) -> String {
    let plain = clip(text, usize::MAX / 8);
    let n = plain.chars().count();
    if n <= max {
        return plain;
    }
    let start = plain.char_indices().nth(n - max).map_or(0, |(i, _)| i);
    let cut = &plain[start..];
    format!("…{}", cut.split_once(' ').map_or(cut, |(_, rest)| rest))
}

fn classify_kind(kind: &str) -> EntryKind {
    match kind {
        "message"
        | "reply"
        | "request_reply"
        | "user_message"
        | "requester_message"
        | "request_message_sent"
        | "invitation"
        | "invitation_response"
        | "contribution_proposal" => EntryKind::Dialogue,
        "delivery" | "request_delivery" | "delivery_check" | "package_review" => {
            EntryKind::Delivery
        }
        "tool_result"
        | "delegated_task_claimed"
        | "delegated_task_progress"
        | "delegated_task_completed"
        | "delegated_task_cancelled"
        | "delegated_consultation" => EntryKind::Tool,
        "outcome_changed" => EntryKind::Outcome,
        "agreement_proposed" | "agreement_response" => EntryKind::Agreement,
        _ => EntryKind::System,
    }
}

fn check_passed(body: &Value) -> bool {
    if body["process_started"].is_boolean() {
        widgets::classify_receiving_check(body).1
    } else {
        body["success"] == true
    }
}

/// Collapse whitespace into a single line without stripping path/command characters.
fn truncate_inline(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut space = false;
    let mut truncated = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if space {
            if count + 1 > max {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            space = false;
        }
        if count + 1 > max {
            truncated = true;
            break;
        }
        out.push(c);
        count += 1;
    }
    if truncated {
        format!(
            "{}…",
            out.trim_end_matches([',', ';', ':', '.', '…', ' '])
        )
    } else {
        out
    }
}

/// Compact display form for an active tool target (basename for paths, clipped for commands/URLs).
fn short_tool_target(target: &str) -> String {
    let trimmed = target.trim();
    if !trimmed.contains(char::is_whitespace) && !trimmed.contains("://") {
        let no_slash = trimmed.trim_end_matches('/');
        if let Some(base) = no_slash.rsplit('/').next().filter(|b| !b.is_empty()) {
            return truncate_inline(base, 48);
        }
    }
    truncate_inline(trimmed, 48)
}

fn human_tool_name(tool: &str) -> &str {
    match tool.trim() {
        "persona.initialize" => "Forging compass",
        "persona.patch" => "Character revision",
        "persona.assess" => "Character assessment",
        "result.deliver" => "Delivery package",
        "result.review" => "Package review",
        "peer.message" | "peer.respond" => "Peer message",
        "peer.invite" => "Peer invitation",
        "work.outcome" => "Outcome update",
        "work.agreement" => "Team agreement",
        "work.commitment" => "Commitment update",
        "human.request" => "Operator request",
        "asset.read" => "Read asset",
        "asset.save" => "Saved asset",
        "asset.register" => "Registered asset",
        "asset.import" => "Imported asset",
        "workspace.read" | "workspace.open" => "Read file",
        "workspace.write" => "Wrote file",
        "workspace.edit" => "Edited file",
        "workspace.bundle" => "Workspace bundle",
        "command.local" | "command.run" | "host.command" => "Command",
        other => other,
    }
}

fn looks_like_protocol_handle(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| {
        matches!(
            c,
            '(' | ')' | '[' | ']' | ',' | ';' | '.' | ':' | '?' | '!' | '"' | '\'' | '`'
        )
    });
    if let Some(hex) = t.strip_prefix("object:") {
        return hex.len() >= 16 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(hex) = t.strip_prefix("work-") {
        return hex.len() >= 12 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(hex) = t.strip_prefix("asset-") {
        if hex.len() >= 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return true;
        }
    }
    if let Some((prefix, rev)) = t.rsplit_once('@') {
        if !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_digit()) {
            let lower = prefix.to_ascii_lowercase();
            return lower.starts_with("asset-")
                || lower.starts_with("asset:")
                || lower.starts_with("delivery:")
                || lower.starts_with("delivery-")
                || lower.starts_with("outcome:")
                || lower.starts_with("outcome-")
                || lower.starts_with("experience:")
                || lower.starts_with("candidate:")
                || lower.starts_with("package_review:")
                || lower.starts_with("agreement:")
                || lower.starts_with("human_request:")
                || lower.starts_with("help-")
                || lower.starts_with("work:")
                || lower.starts_with("work-")
                || lower.starts_with("persona:");
        }
    }
    false
}

fn resolve_asset_handle_name<'a>(
    tok: &str,
    asset_names: &'a BTreeMap<String, String>,
) -> Option<&'a str> {
    if asset_names.is_empty() {
        return None;
    }
    let bare = tok.trim_matches(|c: char| {
        matches!(
            c,
            '(' | ')' | '[' | ']' | ',' | ';' | '.' | ':' | '?' | '!' | '"' | '\'' | '`'
        )
    });
    asset_names
        .get(bare)
        .or_else(|| {
            bare.strip_prefix("asset:")
                .and_then(|rest| asset_names.get(rest))
        })
        .or_else(|| {
            bare.rsplit_once('@').and_then(|(base, _)| {
                asset_names.get(base).or_else(|| {
                    base.strip_prefix("asset:")
                        .and_then(|rest| asset_names.get(rest))
                })
            })
        })
        .map(String::as_str)
        .filter(|name| !name.is_empty())
}

fn sanitize_line_tokens(raw: &str, asset_names: Option<&BTreeMap<String, String>>) -> String {
    let mut out = String::with_capacity(raw.len());
    for tok in raw.split_whitespace() {
        // Handle parenthesized or bracketed protocol handles like `(asset-eafbfd1d8947@1).`
        let trail_after_close_start = tok
            .rfind(|c: char| !matches!(c, ',' | ';' | '.' | ':' | '?' | '!'))
            .map_or(0, |i| i + tok[i..].chars().next().map_or(0, char::len_utf8));
        let (head, outer_trail) = (&tok[..trail_after_close_start], &tok[trail_after_close_start..]);
        let is_wrapped_handle = ((head.starts_with('(') && head.ends_with(')'))
            || (head.starts_with('[') && head.ends_with(']')))
            && looks_like_protocol_handle(head);
        if is_wrapped_handle {
            if let Some(fname) =
                asset_names.and_then(|m| resolve_asset_handle_name(head, m))
            {
                if !out.contains(fname) {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push('(');
                    out.push_str(fname);
                    out.push(')');
                }
            }
            if !outer_trail.is_empty() {
                out.push_str(outer_trail);
            }
            continue;
        }
        if looks_like_protocol_handle(tok) {
            let trailing_start = tok
                .rfind(|c: char| !matches!(c, ',' | ';' | '.' | ':' | '?' | '!' | ')' | ']'))
                .map_or(0, |i| i + tok[i..].chars().next().map_or(0, char::len_utf8));
            let trailing = &tok[trailing_start..];
            if let Some(fname) =
                asset_names.and_then(|m| resolve_asset_handle_name(tok, m))
            {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(fname);
                out.push_str(trailing);
                continue;
            }
            let lower = tok.to_ascii_lowercase();
            let replacement = if lower.contains("delivery") {
                "delivery"
            } else if lower.contains("outcome") {
                "outcome"
            } else if lower.contains("asset") {
                "asset"
            } else {
                "record"
            };
            let prev_matches = out
                .split_whitespace()
                .next_back()
                .is_some_and(|w| w.eq_ignore_ascii_case(replacement));
            if !prev_matches {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(replacement);
            }
            out.push_str(trailing);
            continue;
        }
        let lead_len = tok
            .find(|c: char| !matches!(c, '(' | '[' | '"' | '\'' | '`'))
            .unwrap_or(tok.len());
        let trail_start = tok
            .rfind(|c: char| {
                !matches!(c, ')' | ']' | '"' | '\'' | '`' | ',' | ';' | '.' | ':' | '?' | '!')
            })
            .map_or(lead_len, |i| {
                i + tok[i..].chars().next().map_or(0, char::len_utf8)
            });
        let (lead, core, trail) = if lead_len <= trail_start {
            (
                &tok[..lead_len],
                &tok[lead_len..trail_start],
                &tok[trail_start..],
            )
        } else {
            ("", tok, "")
        };
        let at_start = out.is_empty();
        let mapped = match core {
            "result.deliver" => {
                if at_start {
                    "Delivering package"
                } else {
                    "delivery"
                }
            }
            "result.review" | "peer_review" | "package_review" => {
                if at_start {
                    "Peer review"
                } else {
                    "peer review"
                }
            }
            "user_message" => "your reply",
            "persona.initialize" => "Forging compass",
            "peer.message" | "peer.respond" => {
                if at_start {
                    "Peer message"
                } else {
                    "peer message"
                }
            }
            "peer.invite" => {
                if at_start {
                    "Peer invitation"
                } else {
                    "peer invitation"
                }
            }
            "work.outcome" => {
                if at_start {
                    "Outcome update"
                } else {
                    "outcome update"
                }
            }
            "work.agreement" => {
                if at_start {
                    "Team agreement"
                } else {
                    "team agreement"
                }
            }
            "human.request" | "human_request" => {
                if at_start {
                    "Operator request"
                } else {
                    "operator request"
                }
            }
            "delivery_check" => {
                if at_start {
                    "Delivery check"
                } else {
                    "delivery check"
                }
            }
            _ => core,
        };
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(lead);
        out.push_str(mapped);
        out.push_str(trail);
    }
    out
}

fn sanitize_stage_text_with_assets(
    raw: &str,
    max: usize,
    asset_names: Option<&BTreeMap<String, String>>,
) -> String {
    let mut cur = raw.trim_matches('\u{feff}').trim();
    for _ in 0..4 {
        let before = cur;
        cur = strip_turn_harness_prefix(cur);
        if let Some(rest) = cur
            .strip_prefix("Tools: ")
            .or_else(|| cur.strip_prefix("Tool: "))
        {
            if let Some((tools_part, body)) = rest.split_once(" · ") {
                let tools_trim = tools_part.trim();
                if !tools_trim.is_empty()
                    && tools_trim.contains('.')
                    && tools_trim.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b',' | b' ')
                    })
                {
                    cur = body.trim_start();
                }
            }
        }
        if cur == before {
            break;
        }
    }
    let cleaned = sanitize_line_tokens(cur, asset_names);
    clip(&cleaned, max)
}

/// Strip raw internal protocol handles (`(asset-...@1)`, `asset:...@1`, `object:<hex>`)
/// and humanize raw tool/event identifiers (`result.deliver`, `peer_review`, `user_message`,
/// `persona.initialize`) for Stage card prose without altering retained records.
pub(crate) fn sanitize_stage_text(raw: &str, max: usize) -> String {
    sanitize_stage_text_with_assets(raw, max, None)
}

fn sanitize_multiline_handles(
    raw: &str,
    asset_names: &BTreeMap<String, String>,
) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    let mut first = true;
    for line in normalized.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains('@')
            || trimmed.contains("object:")
            || trimmed.contains("asset-")
            || trimmed.contains("work-")
        {
            out.push_str(&sanitize_line_tokens(trimmed, Some(asset_names)));
        } else {
            out.push_str(line.trim_end());
        }
    }
    out.trim().to_owned()
}

fn humanize_next_step_text(raw: &str, asset_names: &BTreeMap<String, String>) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed {
        "result.deliver" | "work.deliver" | "delivery.issue" | "delivery.create" => {
            return "Delivering package".to_owned();
        }
        "peer_review" | "result.review" | "work.review" | "package_review"
        | "delivery.review" => {
            return "Peer review".to_owned();
        }
        "user_message" | "human_reply" | "operator_reply" => {
            return "your reply".to_owned();
        }
        "persona.initialize" => return "Forging compass".to_owned(),
        "human.request" | "work.request" | "human_request" => {
            return "Operator request".to_owned();
        }
        "peer.message" | "peer.respond" => return "Peer message".to_owned(),
        "peer.invite" => return "Inviting peer".to_owned(),
        "work.outcome" | "outcome.update" | "outcome.create" => {
            return "Updating outcome".to_owned();
        }
        "work.handoff" | "handoff.offer" | "handoff.accept" => return "Handoff".to_owned(),
        "work.agreement" | "agreement.propose" | "agreement.endorse" => {
            return "Team agreement".to_owned();
        }
        "delivery_check" => return "Delivery check".to_owned(),
        "workspace.write" => return "Writing file".to_owned(),
        "workspace.edit" => return "Editing file".to_owned(),
        "command.local" | "command.run" => return "Running command".to_owned(),
        _ => {}
    }
    if !trimmed.contains(char::is_whitespace)
        && trimmed.contains('_')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return title(trimmed);
    }
    sanitize_stage_text_with_assets(trimmed, 160, Some(asset_names))
}

fn strip_turn_harness_prefix(s: &str) -> &str {
    let trimmed = s.trim_start();
    if trimmed.len() >= 7
        && trimmed
            .get(..6)
            .is_some_and(|h| h.eq_ignore_ascii_case("[turn "))
    {
        if let Some(close) = trimmed.find(']').filter(|&i| i < 80) {
            let inside = &trimmed[6..close];
            if inside.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                return trimmed[close + 1..]
                    .trim_start_matches(|c: char| {
                        c.is_whitespace() || matches!(c, ':' | '·' | '-' | '—' | '–')
                    });
            }
        }
    }
    trimmed
}

fn strip_live_preview_label_prefix(s: &str) -> &str {
    let trimmed = s.trim_start();
    for prefix in [
        "Thinking: ",
        "Working: ",
        "Note: ",
        "Model: ",
        "Context: ",
        "Maintenance: ",
        "Continuation: ",
        "Message: ",
        "Inviting: ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return rest.trim_start();
        }
    }
    trimmed
}

fn strip_tools_scaffolding(s: &str) -> (Option<LivePreviewKind>, Option<&str>) {
    let trimmed = s.trim_start();
    let Some(rest) = trimmed.strip_prefix("Tools: ") else {
        return (None, Some(trimmed));
    };
    let (tools_part, body_opt) = match rest.split_once(" · ") {
        Some((tools, body)) => (tools.trim(), Some(body.trim_start())),
        None => (rest.trim(), None),
    };
    let is_peer = tools_part.contains("peer.message") || tools_part.contains("peer.invite");
    let kind = if is_peer {
        Some(LivePreviewKind::PeerMessage)
    } else if tools_part.contains("peer.respond") {
        Some(LivePreviewKind::Decision)
    } else {
        Some(LivePreviewKind::ToolPlan)
    };
    (kind, body_opt.filter(|b| !b.is_empty()))
}

fn extract_peer_target_prefix(s: &str) -> Option<(String, &str)> {
    let trimmed = s.trim_start();
    let rest = trimmed
        .strip_prefix("To ")
        .or_else(|| trimmed.strip_prefix("Inviting "))?;
    let (target, body) = rest.split_once(": ")?;
    let t = target.trim();
    if !t.is_empty()
        && t != "*"
        && t.len() <= 64
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b':'))
    {
        Some((t.to_owned(), body.trim_start()))
    } else {
        None
    }
}

fn is_suppressed_live_voice_stub(cleaned: &str, persona_id: &str, persona_label: &str) -> bool {
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || is_runtime_bookkeeping_text(trimmed) {
        return true;
    }
    // Suppress bare machine tool names (e.g. "peer.message", "workspace.write", "result.deliver")
    if !trimmed.contains(char::is_whitespace)
        && trimmed.contains('.')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return true;
    }
    let char_count = trimmed.chars().count();
    // Suppress < 24-char single-word echo stubs like "Working: Solis" -> "Solis"
    if char_count < 24 && trimmed.split_whitespace().count() <= 1 {
        return true;
    }
    let bare_alpha = trimmed.trim_matches(|c: char| !c.is_alphanumeric());
    if char_count < 24
        && (bare_alpha.eq_ignore_ascii_case(persona_id)
            || bare_alpha.eq_ignore_ascii_case(persona_label))
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("awaiting the next human prompt")
        || lower.contains("awaiting next human prompt")
        || lower.contains("waiting for the next human prompt")
        || lower.contains("awaiting the next prompt")
    {
        return true;
    }
    if lower.contains("finished round")
        || lower.contains("completed round")
        || lower.contains("finished its turn")
        || lower.contains("completed its turn")
        || lower.contains("ready for the next round")
    {
        return true;
    }
    let starts_with_self = (!persona_label.is_empty()
        && lower
            .strip_prefix(&persona_label.to_ascii_lowercase())
            .is_some_and(|r| r.starts_with(char::is_whitespace)))
        || (!persona_id.is_empty()
            && lower
                .strip_prefix(&persona_id.to_ascii_lowercase())
                .is_some_and(|r| r.starts_with(char::is_whitespace)));
    if (starts_with_self || char_count <= 160)
        && (lower.contains("finished turn")
            || lower.contains("completed turn")
            || lower.contains("turn complete")
            || lower.contains("round complete"))
    {
        return true;
    }
    false
}

/// Clean a live preview / reasoning / peer / reply text channel:
/// strips harness prefixes (`[Turn N · <id>]`, `Thinking:`, `Working:`, `Note:`,
/// `Tools: peer.message · `), extracts any `To <target>:` routing metadata,
/// sanitizes raw handles, and suppresses short echo stubs and third-person boilerplate.
fn clean_live_voice_channel(
    raw: &str,
    persona_id: &str,
    persona_label: &str,
    asset_names: &BTreeMap<String, String>,
) -> (Option<LivePreviewKind>, Option<String>, Option<String>) {
    let mut cur = raw
        .trim_matches('\u{feff}')
        .trim_start_matches(['\r', '\n'])
        .trim();
    if cur.is_empty() {
        return (None, None, None);
    }
    let mut inferred_kind: Option<LivePreviewKind> = None;
    let mut extracted_target: Option<String> = None;
    for _ in 0..4 {
        let before = cur;
        cur = strip_live_preview_label_prefix(cur);
        let (tools_kind, after_tools) = strip_tools_scaffolding(cur);
        if tools_kind.is_some() {
            inferred_kind = inferred_kind.or(tools_kind);
        }
        match after_tools {
            Some(next) => cur = next,
            None => return (inferred_kind, extracted_target, None),
        }
        cur = strip_turn_harness_prefix(cur);
        if let Some((target, body)) = extract_peer_target_prefix(cur) {
            if extracted_target.is_none() {
                extracted_target = Some(target);
            }
            inferred_kind = inferred_kind.or(Some(LivePreviewKind::PeerMessage));
            cur = body;
        }
        if cur == before {
            break;
        }
    }
    let sanitized = sanitize_multiline_handles(cur, asset_names);
    if is_suppressed_live_voice_stub(&sanitized, persona_id, persona_label) {
        return (inferred_kind, extracted_target, None);
    }
    (inferred_kind, extracted_target, Some(sanitized))
}

type AssetMetaRow<'a> = (&'a str, Option<u64>, &'a str, Option<u64>, Option<&'a str>);
type AssetMetaMap<'a> = BTreeMap<&'a str, AssetMetaRow<'a>>;

fn resolve_delivery_artifact(
    href: &str,
    asset_meta: &AssetMetaMap<'_>,
) -> DeliveryArtifact {
    let (resolved_path, size, media, revision, blob) = match asset_meta.get(href).copied() {
        Some((p, sz, m, rev, b)) => (
            (!p.is_empty()).then_some(p),
            sz,
            m,
            rev.or_else(|| {
                href.rsplit_once('@')
                    .and_then(|(_, r)| r.parse::<u64>().ok())
            }),
            b.filter(|s| !s.is_empty()).map(str::to_owned),
        ),
        None => (
            None,
            None,
            "",
            href.rsplit_once('@')
                .and_then(|(_, r)| r.parse::<u64>().ok()),
            href.strip_prefix("object:")
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        ),
    };
    let path = resolved_path.unwrap_or(href);
    let name = match resolved_path {
        Some(p) => p.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or(p),
        None => href.strip_prefix("asset:").unwrap_or(href),
    };
    let fmt = crate::desktop::renderers::probe_path(path, (!media.is_empty()).then_some(media));
    DeliveryArtifact {
        reference: href.to_owned(),
        name: name.to_owned(),
        path: path.to_owned(),
        badge: fmt.tag,
        color: [fmt.color.r(), fmt.color.g(), fmt.color.b()],
        size,
        media: media.to_owned(),
        revision,
        blob,
    }
}

/// Human-readable one-line summary for a `tool_result` event using `tool_outcome` metadata.
fn summarize_tool_result(body: &Value, outcome: &Value) -> String {
    let tool = s(body, "tool");
    let tool_display = human_tool_name(tool);
    let label = s(outcome, "label").trim();
    let file_path = s(outcome, "file_path").trim();
    let program = outcome["program"]
        .as_str()
        .or_else(|| outcome["local_launcher"]["path"].as_str())
        .map(|p| p.trim().rsplit('/').next().unwrap_or(p.trim()))
        .filter(|p| !p.is_empty());
    let problem = outcome["problem"] == true;
    let err = outcome["error"]
        .as_str()
        .or_else(|| outcome["failure"].as_str())
        .map(str::trim)
        .filter(|e| !e.is_empty());

    let core = if !label.is_empty() && label != "Recorded" {
        if label == "Failed" {
            match (program, err) {
                (Some(prog), Some(e)) => format!("{tool_display} ({prog}) failed · {e}"),
                (Some(prog), None) => format!("{tool_display} ({prog}) failed"),
                (None, Some(e)) => format!("{tool_display} failed · {e}"),
                (None, None) => format!("{tool_display} failed"),
            }
        } else if matches!(
            tool,
            "command.local" | "command.run" | "host.command" | "host.start"
        ) {
            match program {
                Some(prog) if !label.contains(prog) => format!("{label} · {prog}"),
                _ => label.to_owned(),
            }
        } else if !file_path.is_empty() && !label.contains(file_path) {
            format!("{label} · {file_path}")
        } else {
            label.to_owned()
        }
    } else if !file_path.is_empty() {
        let verb = match tool {
            "asset.register" => "Registered",
            "asset.save" => "Saved",
            "asset.import" => "Imported",
            "asset.organize" => "Updated",
            "workspace.write" => "Wrote",
            "workspace.edit" => "Edited",
            _ => "",
        };
        if verb.is_empty() {
            format!("{tool_display} · {file_path}")
        } else {
            format!("{verb} {file_path}")
        }
    } else if let Some(prog) = program {
        format!("{tool_display} · {prog}")
    } else if let Some(e) = err {
        format!("{tool_display} · {e}")
    } else if !label.is_empty() && !tool_display.is_empty() {
        format!("{tool_display} · {label}")
    } else {
        tool_display.to_owned()
    };

    if !problem {
        return core;
    }
    let lower = core.to_ascii_lowercase();
    let already_flagged = lower.contains("fail")
        || lower.contains("error")
        || lower.contains("timed out")
        || lower.contains("warning")
        || lower.contains("signal")
        || lower.contains("did not start");
    match err.filter(|e| !core.contains(e)) {
        Some(e) if already_flagged => format!("{core} · {e}"),
        Some(e) => format!("⚠ {core} · {e}"),
        None if already_flagged => core,
        None => format!("⚠ {core}"),
    }
}

fn provider_route_label(provider: &Value) -> String {
    provider["evidence"]["transport_profile"]
        .as_str()
        .and_then(crate::desktop::providers::transport_label)
        .or_else(|| {
            serde_json::from_value::<ai_personas::provider::AccessMode>(provider["mode"].clone())
                .ok()
                .and_then(|mode| crate::desktop::providers::transport_label(mode.profile()))
        })
        .unwrap_or("")
        .to_owned()
}

fn connection_change_route(body: &Value) -> String {
    if let Some(label) = body["transport_profile"]
        .as_str()
        .and_then(crate::desktop::providers::transport_label)
        .or_else(|| {
            serde_json::from_value::<ai_personas::provider::AccessMode>(body["mode"].clone())
                .ok()
                .and_then(|mode| crate::desktop::providers::transport_label(mode.profile()))
        })
    {
        return label.to_owned();
    }
    match s(body, "workspace_connection") {
        "local_llm" => "Local LLM".to_owned(),
        "colab_cli" => "Google Colab CLI".to_owned(),
        "openrouter_key_file" => "OpenRouter API key".to_owned(),
        "platform_key_file" => "OpenAI API key".to_owned(),
        "codex_oauth" => "ChatGPT OAuth".to_owned(),
        "" => String::new(),
        other => other.replace('_', " "),
    }
}

fn connection_change_models(body: &Value) -> Vec<&str> {
    let mut models = Vec::new();
    for ch in body["personas_changed"].as_array().into_iter().flatten() {
        if let Some(m) = ch["model"].as_str().map(str::trim).filter(|m| !m.is_empty()) {
            if !models.contains(&m) {
                models.push(m);
            }
        }
    }
    models
}

fn summarize_connection_change(body: &Value) -> String {
    let route = connection_change_route(body);
    let models = connection_change_models(body);
    let model_note = match models.as_slice() {
        [] => String::new(),
        [only] => format!(" ({only})"),
        [first, rest @ ..] => format!(" ({first}, +{})", rest.len()),
    };
    if route.is_empty() && model_note.is_empty() {
        "Connection changed".to_owned()
    } else if route.is_empty() {
        format!("Connection changed ·{}", model_note.trim_start())
    } else {
        format!("Connection changed · {route}{model_note}")
    }
}

fn derive_workspace_route_label(personas: &SharedPersonas) -> Option<String> {
    let mut routes: Vec<(&str, bool)> = personas
        .iter()
        .filter(|p| (p.live || !p.works.is_empty()) && !p.provider_route.trim().is_empty())
        .map(|p| (p.provider_route.as_str(), p.live))
        .collect();
    if routes.is_empty() {
        routes = personas
            .iter()
            .filter(|p| !p.provider_route.trim().is_empty())
            .map(|p| (p.provider_route.as_str(), p.live))
            .collect();
    }
    let first = routes.first()?.0;
    if routes.iter().all(|(r, _)| *r == first) {
        return Some(first.to_owned());
    }
    let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (route, is_live) in &routes {
        let entry = counts.entry(*route).or_default();
        entry.0 += 1;
        if *is_live {
            entry.1 += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(route, (total, live))| {
            let first_pos = routes
                .iter()
                .position(|(r, _)| r == route)
                .unwrap_or(usize::MAX);
            (*total, *live, std::cmp::Reverse(first_pos))
        })
        .map(|(route, _)| route.to_owned())
}

fn workcell_event_badge(body: &Value) -> Option<String> {
    let requested = body["surface"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let exec_surface = body["execution_surface"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let exec_transport = body["execution_transport"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let surface = requested.or(exec_surface).map(|raw| {
        compute_workcell_surface_label(
            requested.unwrap_or(raw),
            exec_surface,
            exec_transport,
        )
    });
    let model = body["effective_model_name"]
        .as_str()
        .or_else(|| body["effective_model"].as_str())
        .or_else(|| body["model"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::desktop::design::short_model_badge);
    match (surface, model) {
        (Some(s), Some(m)) => Some(format!("{s} · {m}")),
        (Some(s), None) => Some(s),
        (None, Some(m)) => Some(m),
        (None, None) => None,
    }
}

fn format_status_token(raw: &str) -> String {
    match raw {
        "claimed_complete" => "complete".to_owned(),
        other => other.replace('_', " "),
    }
}

/// One readable line per event kind.
fn summarize(event: &Value) -> String {
    let body = &event["body"];
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| body[*k].as_str().filter(|t| !t.trim().is_empty()))
            .unwrap_or("")
    };
    let kind = s(event, "kind");
    let line = match kind {
        "message"
        | "reply"
        | "request_reply"
        | "user_message"
        | "requester_message"
        | "request_message_sent" => text(&["text", "message", "summary"]).to_owned(),
        "tool_result" => summarize_tool_result(body, &event["tool_outcome"]),
        "delivery" | "request_delivery" => {
            let rec = &body["record"];
            let title_str = body["title"]
                .as_str()
                .or(rec["title"].as_str())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or("");
            let scope = format_status_token(
                body["scope"]
                    .as_str()
                    .or(rec["scope"].as_str())
                    .unwrap_or(""),
            );
            if title_str.is_empty() {
                format!("Delivery record · {scope}")
            } else {
                format!("Delivered “{title_str}” · {scope}")
            }
        }
        "delivery_check" => {
            let verdict = if check_passed(body) {
                "Check passed"
            } else {
                "Check failed"
            };
            format!("{verdict} · {}", text(&["purpose", "program"]))
        }
        "outcome_changed" => format!(
            "Outcome {} · {}",
            format_status_token(s(body, "state")),
            text(&["description"])
        ),
        "invitation" => format!("Invited · {}", text(&["contribution", "text"])),
        "contribution_proposal" => {
            let detail = text(&["contribution", "text", "reason"]);
            if detail.is_empty() {
                "Proposed contribution".to_owned()
            } else {
                format!("Proposed contribution · {detail}")
            }
        }
        "invitation_response" => {
            let verdict = if body["accept"] == true { "Joined" } else { "Declined" };
            let commitment = text(&["commitment"]);
            let reason = text(&["reason"]);
            match (commitment.is_empty(), reason.is_empty()) {
                (false, false) if reason != commitment => {
                    format!("{verdict} · {commitment} — {reason}")
                }
                (false, _) => format!("{verdict} · {commitment}"),
                (true, false) => format!("{verdict} · {reason}"),
                (true, true) => verdict.to_owned(),
            }
        }
        "package_review" => format!("Review {} · {}", s(body, "verdict"), text(&["criterion"])),
        "agreement_proposed" => {
            let title_str = text(&["title", "scope", "reason"]);
            if title_str.is_empty() {
                "Proposed agreement".to_owned()
            } else {
                format!("Proposed agreement · {title_str}")
            }
        }
        "agreement_response" => {
            let pos = s(body, "position");
            let title_str = text(&["title"]);
            let reason = text(&["reason"]);
            let detail = match (title_str.is_empty(), reason.is_empty()) {
                (false, false) if reason != title_str => format!("{title_str} — {reason}"),
                (false, _) => title_str.to_owned(),
                (true, false) => reason.to_owned(),
                (true, true) => String::new(),
            };
            if detail.is_empty() {
                format!("Agreement {pos}")
            } else {
                format!("Agreement {pos} · {detail}")
            }
        }
        "model_changed" => format!("Character changed · epoch {}", body["epoch"]),
        "appraisal_selected" => format!("Felt · {}", text(&["reason"])),
        "decision_rejected" => format!("Decision rejected · {}", text(&["reason"])),
        "provider_failure" => {
            let detail = event["failed_call"]["summary"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| text(&["summary", "reason", "error"]));
            if detail.is_empty() {
                "Provider failure".to_owned()
            } else {
                format!("Provider failure · {detail}")
            }
        }
        "runner_failure" => {
            let detail = text(&["error", "reason", "summary"]);
            if detail.is_empty() {
                "Runner failure".to_owned()
            } else {
                format!("Runner failure · {detail}")
            }
        }
        "workspace_connection_changed" => summarize_connection_change(body),
        "delegated_task_claimed" => {
            let badge = workcell_event_badge(body);
            let task_id = text(&["task_id"]);
            match (badge, task_id.is_empty()) {
                (Some(b), _) => format!("Workcell claimed · {b}"),
                (None, false) => format!("Workcell claimed · {task_id}"),
                (None, true) => "Workcell claimed".to_owned(),
            }
        }
        "delegated_task_progress" => {
            let badge = workcell_event_badge(body);
            let milestone = text(&["milestone", "summary", "text"]);
            match (badge, milestone.is_empty()) {
                (Some(b), false) => format!("Workcell {b} · {milestone}"),
                (Some(b), true) => format!("Workcell progress · {b}"),
                (None, false) => format!("Workcell progress · {milestone}"),
                (None, true) => "Workcell progress".to_owned(),
            }
        }
        "delegated_task_completed" => {
            let badge = workcell_event_badge(body);
            let status = s(body, "status").trim();
            let verb = if status.eq_ignore_ascii_case("failed") {
                "Workcell failed"
            } else {
                "Workcell completed"
            };
            let summary = text(&["summary", "text", "error", "reason"]);
            match (badge, summary.is_empty()) {
                (Some(b), false) => format!("{verb} ({b}) · {summary}"),
                (Some(b), true) => format!("{verb} · {b}"),
                (None, false) => format!("{verb} · {summary}"),
                (None, true) => verb.to_owned(),
            }
        }
        "delegated_task_cancelled" => {
            let badge = workcell_event_badge(body);
            let reason = text(&["reason", "summary"]);
            match (badge, reason.is_empty()) {
                (Some(b), false) => format!("Workcell cancelled ({b}) · {reason}"),
                (Some(b), true) => format!("Workcell cancelled · {b}"),
                (None, false) => format!("Workcell cancelled · {reason}"),
                (None, true) => "Workcell cancelled".to_owned(),
            }
        }
        "delegated_consultation" => {
            let badge = workcell_event_badge(body);
            let question = text(&["question", "text", "summary"]);
            match (badge, question.is_empty()) {
                (Some(b), false) => format!("Workcell consultation ({b}) · {question}"),
                (Some(b), true) => format!("Workcell consultation · {b}"),
                (None, false) => format!("Workcell consultation · {question}"),
                (None, true) => "Workcell consultation".to_owned(),
            }
        }
        "explicit_resume" => "Resume requested".to_owned(),
        _ => {
            let detail = text(&[
                "text",
                "contribution",
                "summary",
                "milestone",
                "title",
                "reason",
                "description",
                "question",
                "error",
            ]);
            let name = kind.replace('_', " ");
            if detail.is_empty() {
                name
            } else {
                format!("{name} · {detail}")
            }
        }
    };
    sanitize_stage_text(&line, 200)
}

/// Paragraph-preserving full body text for drawer & event inspection (≤ 1800 chars).
fn full_text(event: &Value, package_reviews: &BTreeMap<String, PackageReviewRecord>) -> String {
    let body = &event["body"];
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| body[*k].as_str().filter(|t| !t.trim().is_empty()))
            .unwrap_or("")
    };
    let kind = s(event, "kind");
    let raw = match kind {
        "message"
        | "reply"
        | "request_reply"
        | "user_message"
        | "requester_message"
        | "request_message_sent" => text(&["text", "message", "summary"]).to_owned(),
        "delivery" | "request_delivery" => {
            let rec = &body["record"];
            let title_str = body["title"]
                .as_str()
                .or(rec["title"].as_str())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or("");
            let scope = format_status_token(
                body["scope"]
                    .as_str()
                    .or(rec["scope"].as_str())
                    .unwrap_or(""),
            );
            let supported_use = body["supported_use"]
                .as_str()
                .or(rec["supported_use"].as_str())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or("");
            let mut parts = Vec::new();
            if !title_str.is_empty() {
                if scope.is_empty() {
                    parts.push(title_str.to_owned());
                } else {
                    parts.push(format!("{title_str} ({scope})"));
                }
            } else if !scope.is_empty() {
                parts.push(format!("Delivery record ({scope})"));
            }
            if !supported_use.is_empty() {
                parts.push(supported_use.to_owned());
            }
            parts.join("\n\n")
        }
        "delivery_check" => {
            let verdict = if check_passed(body) {
                "Check passed"
            } else {
                "Check failed"
            };
            let program = s(body, "program");
            let purpose = text(&["purpose"]);
            let err = text(&["error"]);
            let mut parts = Vec::new();
            if program.is_empty() {
                parts.push(verdict.to_owned());
            } else {
                parts.push(format!("{verdict} · {program}"));
            }
            if !purpose.is_empty() {
                parts.push(purpose.to_owned());
            }
            if !err.is_empty() {
                parts.push(err.to_owned());
            }
            parts.join("\n\n")
        }
        "outcome_changed" => {
            let state = format_status_token(s(body, "state"));
            let desc = text(&["description"]);
            if desc.is_empty() {
                format!("Outcome {state}")
            } else if state.is_empty() {
                desc.to_owned()
            } else {
                format!("Outcome {state}\n\n{desc}")
            }
        }
        "invitation" | "contribution_proposal" => {
            text(&["contribution", "text", "reason"]).to_owned()
        }
        "invitation_response" => {
            let verdict = if body["accept"] == true { "Joined" } else { "Declined" };
            let commitment = text(&["commitment"]);
            let reason = text(&["reason"]);
            let mut parts = vec![verdict.to_owned()];
            if !commitment.is_empty() {
                parts.push(commitment.to_owned());
            }
            if !reason.is_empty() && reason != commitment {
                parts.push(reason.to_owned());
            }
            parts.join("\n\n")
        }
        "package_review" => {
            let loaded = body["reference"]
                .as_str()
                .and_then(|r| package_reviews.get(r));
            let verdict = non_empty_str(s(body, "verdict"))
                .or_else(|| loaded.and_then(|r| non_empty_str(&r.verdict)))
                .unwrap_or("");
            let criterion = non_empty_str(text(&["criterion"]))
                .or_else(|| loaded.and_then(|r| non_empty_str(&r.criterion)))
                .unwrap_or("");
            let detail = non_empty_str(text(&[
                "finding",
                "findings",
                "detail",
                "summary",
                "reason",
                "notes",
            ]))
            .or_else(|| loaded.and_then(|r| non_empty_str(&r.finding)))
            .unwrap_or("");
            format_package_review_full_text(verdict, criterion, detail)
        }
        "agreement_proposed" | "agreement_response" => {
            let pos = s(body, "position");
            let title_str = text(&["title"]);
            let detail = text(&["terms", "text", "reason", "summary"]);
            let mut parts = Vec::new();
            if !title_str.is_empty() {
                if pos.is_empty() {
                    parts.push(title_str.to_owned());
                } else {
                    parts.push(format!("{title_str} ({pos})"));
                }
            } else if !pos.is_empty() {
                parts.push(format!("Agreement {pos}"));
            }
            if !detail.is_empty() && detail != title_str {
                parts.push(detail.to_owned());
            }
            parts.join("\n\n")
        }
        "appraisal_selected" => text(&["reason"]).to_owned(),
        "tool_result" => {
            let outcome = &event["tool_outcome"];
            let head = summarize_tool_result(body, outcome);
            let tool = s(body, "tool");
            let file_path = s(outcome, "file_path").trim();
            let detail = outcome["summary"]
                .as_str()
                .or(outcome["error"].as_str())
                .or(outcome["failure"].as_str())
                .or(body["summary"].as_str())
                .or(body["error"].as_str())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("");
            let mut parts = Vec::new();
            if !head.is_empty() {
                parts.push(head);
            } else if !tool.is_empty() {
                parts.push(tool.to_owned());
            }
            if !file_path.is_empty() && !parts.first().is_some_and(|h| h.contains(file_path)) {
                parts.push(file_path.to_owned());
            }
            if !detail.is_empty() && !parts.first().is_some_and(|h| h.contains(detail)) {
                parts.push(detail.to_owned());
            }
            parts.join("\n\n")
        }
        "provider_failure" => {
            let summary = event["failed_call"]["summary"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty());
            let raw_err = text(&["error", "reason", "summary"]).trim();
            let mut parts = Vec::new();
            if let Some(s) = summary {
                parts.push(s.to_owned());
            }
            if !raw_err.is_empty() && summary.is_none_or(|s| !s.contains(raw_err)) {
                parts.push(raw_err.to_owned());
            }
            parts.join("\n\n")
        }
        "runner_failure" => {
            let detail = text(&["error", "reason", "summary"]).trim();
            if detail.is_empty() {
                "Runner failure".to_owned()
            } else {
                detail.to_owned()
            }
        }
        "workspace_connection_changed" => {
            let mut parts = vec![summarize_connection_change(body)];
            let changed: Vec<String> = body["personas_changed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|ch| {
                    let who = s(ch, "persona").trim();
                    let model = s(ch, "model").trim();
                    let effort = s(ch, "effort").trim();
                    if who.is_empty() && model.is_empty() {
                        return None;
                    }
                    let effort_part = if effort.is_empty() || effort == "default" {
                        String::new()
                    } else {
                        format!(" ({effort})")
                    };
                    Some(format!("{who}: {model}{effort_part}"))
                })
                .collect();
            if !changed.is_empty() {
                parts.push(changed.join("\n"));
            }
            parts.join("\n\n")
        }
        "delegated_task_claimed" => {
            let mut parts = Vec::new();
            let head = match workcell_event_badge(body) {
                Some(b) => format!("Workcell claimed · {b}"),
                None => "Workcell claimed".to_owned(),
            };
            parts.push(head);
            let task_id = text(&["task_id"]);
            if !task_id.is_empty() {
                parts.push(format!("Task: {task_id}"));
            }
            parts.join("\n\n")
        }
        "delegated_task_progress" => {
            let mut parts = Vec::new();
            if let Some(b) = workcell_event_badge(body) {
                parts.push(format!("Workcell progress · {b}"));
            }
            let milestone = text(&["milestone", "summary", "text"]);
            if !milestone.is_empty() {
                parts.push(milestone.to_owned());
            }
            parts.join("\n\n")
        }
        "delegated_task_completed" => {
            let status = s(body, "status").trim();
            let verb = if status.eq_ignore_ascii_case("failed") {
                "Workcell failed"
            } else {
                "Workcell completed"
            };
            let head = match workcell_event_badge(body) {
                Some(b) => format!("{verb} · {b}"),
                None => verb.to_owned(),
            };
            let mut parts = vec![head];
            let summary = text(&["summary", "text", "error", "reason"]);
            if !summary.is_empty() {
                parts.push(summary.to_owned());
            }
            parts.join("\n\n")
        }
        "delegated_task_cancelled" => {
            let head = match workcell_event_badge(body) {
                Some(b) => format!("Workcell cancelled · {b}"),
                None => "Workcell cancelled".to_owned(),
            };
            let mut parts = vec![head];
            let reason = text(&["reason", "summary"]);
            if !reason.is_empty() {
                parts.push(reason.to_owned());
            }
            parts.join("\n\n")
        }
        "delegated_consultation" => {
            let head = match workcell_event_badge(body) {
                Some(b) => format!("Workcell consultation · {b}"),
                None => "Workcell consultation".to_owned(),
            };
            let mut parts = vec![head];
            let question = text(&["question", "text", "summary"]);
            if !question.is_empty() {
                parts.push(question.to_owned());
            }
            let opts: Vec<&str> = body["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|o| !o.is_empty())
                .collect();
            if !opts.is_empty() {
                parts.push(format!("Options: {}", opts.join(" | ")));
            }
            parts.join("\n\n")
        }
        _ => text(&[
            "text",
            "message",
            "contribution",
            "description",
            "reason",
            "summary",
            "milestone",
            "title",
            "question",
            "error",
        ])
        .to_owned(),
    };
    let max_chars = if matches!(
        kind,
        "message"
            | "reply"
            | "request_reply"
            | "user_message"
            | "requester_message"
            | "request_message_sent"
            | "delivery"
            | "request_delivery"
            | "package_review"
    ) {
        TIMELINE_FULL_TEXT_MAX_CHARS
    } else {
        1800
    };
    let clipped = clip_paragraphs(&raw, max_chars);
    if clipped.is_empty() {
        summarize(event)
    } else {
        clipped
    }
}

fn links(event: &Value, package_reviews: &BTreeMap<String, PackageReviewRecord>) -> Vec<Node> {
    let mut out = Vec::new();
    let body = &event["body"];
    for key in ["reference", "delivery", "outcome", "supersedes", "reviewed_delivery"] {
        if let Some(r) = body[key].as_str() {
            let node = if r.starts_with("delivery:") {
                Some(Node::Delivery(r.to_owned()))
            } else if r.starts_with("outcome:") {
                Some(Node::Outcome(r.to_owned()))
            } else if r.starts_with("package_review:") {
                package_reviews
                    .get(r)
                    .and_then(|rec| rec.delivery.as_deref())
                    .filter(|d| d.starts_with("delivery:"))
                    .map(|d| Node::Delivery(d.to_owned()))
            } else {
                None
            };
            if let Some(node) = node {
                if !out.contains(&node) {
                    out.push(node);
                }
            }
        }
    }
    if let Some(d) = body["subject"]["delivery"]
        .as_str()
        .filter(|d| d.starts_with("delivery:"))
    {
        let node = Node::Delivery(d.to_owned());
        if !out.contains(&node) {
            out.push(node);
        }
    }
    out
}

#[inline]
fn clamp_unit_finite(val: f32) -> f32 {
    if val.is_finite() {
        val.clamp(-1.0_f32, 1.0_f32)
    } else {
        0.0_f32
    }
}

fn radar_points(eval: &Evaluation) -> Vec<(String, f32)> {
    standard_contract()
        .outputs
        .iter()
        .map(|axis| {
            let label = widgets::radar_axis_label(&axis.id).to_owned();
            let val = eval
                .outputs
                .get(&axis.id)
                .map(|o| o.value)
                .filter(|v| v.is_finite())
                .unwrap_or(0.0) as f32;
            (label, clamp_unit_finite(val))
        })
        .collect()
}

pub(crate) fn eval_vad_partial(eval: &Evaluation) -> Option<[Option<f32>; 3]> {
    let read = |key: &str| {
        eval.appraisal
            .features
            .get(key)
            .and_then(|f| f.value)
            .filter(|v| v.is_finite())
            .map(|v| clamp_unit_finite(v as f32))
    };
    let channels = [read("valence"), read("arousal"), read("dominance")];
    channels.iter().any(Option::is_some).then_some(channels)
}

#[cfg(test)]
fn eval_vad(eval: &Evaluation) -> Option<[f32; 3]> {
    let [v, a, d] = eval_vad_partial(eval)?;
    Some([v.unwrap_or(0.0_f32), a.unwrap_or(0.0_f32), d.unwrap_or(0.0_f32)])
}

/// Resolve the live contextual evaluation strictly from the persona's primary active work
/// (or explicitly scoped work). Never falls through from an active `Baseline` participation
/// to a stale contextual evaluation from an unrelated or dissolved work, and requires
/// `eval.model == baseline.model` whenever provenance is absent (or mismatched).
fn resolve_live_contextual_eval<'a>(
    ordered_parts: &[&Value],
    persona_id: &str,
    baseline: Option<&Evaluation>,
    evaluations: &'a BTreeMap<String, Evaluation>,
    appraisal_provenance: &BTreeMap<(String, String), Value>,
    open_works: &BTreeSet<String>,
    scoped: bool,
) -> Option<&'a Evaluation> {
    let primary = ordered_parts.first()?;
    let w = s(primary, "work");
    if !scoped && !open_works.contains(w) {
        return None;
    }
    let eval_ref = primary["last_evaluation"].as_str()?;
    let eval = evaluations.get(eval_ref)?;
    let prov = appraisal_provenance.get(&(w.to_owned(), persona_id.to_owned()));
    let is_ctx = match prov.and_then(|v| v["basis"].as_str()) {
        Some("contextual") => baseline.is_none_or(|b| eval.model == b.model),
        Some(_) => false,
        None => {
            baseline.is_some_and(|b| eval.model == b.model)
                && eval
                    .appraisal
                    .features
                    .values()
                    .any(|f| f.value.is_some_and(f64::is_finite))
        }
    };
    is_ctx.then_some(eval)
}

const RECENT_DIALOGUE_CAP: usize = 6;
const RECENT_HUMAN_REPLY_CAP: usize = 8;
const RECENT_NODE_CAP: usize = 32;
const MAX_PENDING_INVITATION_KEYS: usize = 256;
const MAX_PENDING_INVITATIONS_PER_KEY: usize = 16;
const MAX_PENDING_PACKAGE_REVIEW_KEYS: usize = 256;
const MAX_PENDING_PACKAGE_REVIEWS_PER_KEY: usize = 16;

fn eval_sigil_axes(eval: &Evaluation, radar: &[(String, f32)]) -> Option<[f32; 12]> {
    if radar.len() < 12 {
        return None;
    }
    let has_any = design::CANONICAL_AXES
        .iter()
        .any(|axis| eval.outputs.get(*axis).is_some_and(|o| o.value.is_finite()));
    if !has_any {
        return None;
    }
    let mut out = [0.0_f32; 12];
    for (slot, (_, val)) in out.iter_mut().zip(radar.iter()) {
        *slot = clamp_unit_finite(*val);
    }
    Some(out)
}

fn insert_recent_seq(list: &mut Vec<i64>, seq: i64, cap: usize) -> bool {
    if list.len() >= cap && list.last().is_some_and(|&oldest| seq <= oldest) {
        return false;
    }
    match list.binary_search_by(|probe| seq.cmp(probe)) {
        Ok(_) => false,
        Err(pos) => {
            list.insert(pos, seq);
            if list.len() > cap {
                list.truncate(cap);
            }
            true
        }
    }
}

fn outcome_base_id(reference: &str) -> Option<&str> {
    reference
        .strip_prefix("outcome:")
        .and_then(|rest| rest.rsplit_once('@').map(|(id, _)| id))
        .filter(|id| !id.is_empty())
}

fn extract_summary_outcome_refs(summary: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = summary;
    while let Some(idx) = rest.find("outcome:") {
        let candidate = &rest[idx..];
        let end = candidate
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '@')))
            .unwrap_or(candidate.len());
        let token = candidate[..end].trim_end_matches('.');
        if outcome_base_id(token).is_some() && !out.contains(&token) {
            out.push(token);
        }
        rest = &candidate[end.max("outcome:".len())..];
    }
    out
}

fn collect_sorted_events<'a>(
    raw: &'a [Value],
    accept: impl Fn(i64) -> bool,
) -> Vec<(i64, &'a Value)> {
    let mut out: Vec<(i64, &'a Value)> = Vec::new();
    let mut prev = i64::MIN;
    let mut sorted_unique = true;
    for event in raw {
        let Some(seq) = event["event"].as_i64().filter(|&q| accept(q)) else {
            continue;
        };
        if seq <= prev {
            sorted_unique = false;
        } else {
            prev = seq;
        }
        out.push((seq, event));
    }
    if !sorted_unique {
        out.sort_by_key(|(seq, _)| *seq);
        out.dedup_by_key(|(seq, _)| *seq);
    }
    out
}

#[derive(Clone, Debug, Default)]
struct WorkEventAcc {
    loaded_count: usize,
    seeded_count: usize,
    max_seq: Option<i64>,
}

impl WorkEventAcc {
    fn seed(&mut self, count: usize, max_seq: i64) {
        self.seeded_count = self.seeded_count.max(count);
        if self.max_seq.is_none_or(|cur| max_seq > cur) {
            self.max_seq = Some(max_seq);
        }
    }

    fn observe(&mut self, seq: i64, seed_cursor: Option<i64>) {
        self.loaded_count += 1;
        if seed_cursor.is_some_and(|sc| seq > sc) {
            self.seeded_count += 1;
        }
        if self.max_seq.is_none_or(|cur| seq > cur) {
            self.max_seq = Some(seq);
        }
    }

    fn count(&self, events_complete: bool) -> usize {
        if events_complete {
            self.loaded_count
        } else {
            self.loaded_count.max(self.seeded_count)
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AuthoredAcc {
    max_seq: Option<i64>,
    max_created: Option<i64>,
    latest_summary_seq: Option<i64>,
    latest_summary: Option<String>,
}

impl AuthoredAcc {
    fn seed(&mut self, max_seq: i64, max_created: i64) {
        if self.max_seq.is_none_or(|cur| max_seq > cur) {
            self.max_seq = Some(max_seq);
            self.max_created = Some(max_created);
        }
    }

    fn observe(&mut self, seq: i64, created: i64, summary: Option<&str>) {
        if self.max_seq.is_none_or(|cur| seq > cur) {
            self.max_seq = Some(seq);
            self.max_created = Some(created);
        }
        if let Some(summary) = summary {
            if self.latest_summary_seq.is_none_or(|cur| seq > cur) {
                self.latest_summary_seq = Some(seq);
                self.latest_summary = Some(summary.to_owned());
            }
        }
    }
}

#[derive(Default, Clone, Debug)]
struct RejectionAcc {
    /// Highest `seq` of an accepted persona turn (including `reply: null` tool/wait
    /// turns via `participation.cursor`), or direct/broadcast operator intervention,
    /// strictly scoped to one `(work, actor)` pair.
    last_reset_seq: Option<i64>,
    /// Observed `decision_rejected` events strictly newer than `last_reset_seq`, keyed by `seq`.
    rejections: BTreeMap<i64, Option<String>>,
}

impl RejectionAcc {
    fn observe_rejection(&mut self, seq: i64, reason: Option<String>) {
        if self.last_reset_seq.is_some_and(|r| seq <= r) {
            return;
        }
        self.rejections.insert(seq, reason);
    }

    fn observe_reset(&mut self, seq: i64) {
        if self.last_reset_seq.is_none_or(|r| seq > r) {
            self.last_reset_seq = Some(seq);
            self.rejections.retain(|&q, _| q > seq);
        }
    }

    fn count(&self) -> u32 {
        self.rejections.len().min(u32::MAX as usize) as u32
    }

    fn last_seq(&self) -> Option<i64> {
        self.rejections.keys().next_back().copied()
    }

    fn snapshot(&self) -> (u32, Option<i64>, Option<String>) {
        let count = self.count();
        if let Some((&seq, reason)) = self.rejections.iter().next_back() {
            (count, Some(seq), reason.clone())
        } else {
            (0, None, None)
        }
    }
}

#[derive(Default)]
struct RecentDirty {
    dialogue: bool,
    dialogue_by_work: bool,
    human_replies: bool,
    human_replies_by_work: bool,
    by_persona: bool,
    by_work: bool,
    by_delivery: bool,
    by_outcome: bool,
}

#[derive(Default)]
struct PeerAcc<'a> {
    count: u32,
    sent_count: u32,
    recv_count: u32,
    last_seq: i64,
    last_snippet: Option<(i64, &'a str)>,
    last_outbound: Option<(i64, &'a str)>,
}

struct RunnerKey {
    observed: bool,
    finishing: bool,
    workers: BTreeMap<String, String>,
}

impl RunnerKey {
    fn from_observation(runner: &RunnerObservation) -> Self {
        match runner {
            RunnerObservation::Observed {
                workers,
                finish_requested_by,
                ..
            } => Self {
                observed: true,
                finishing: finish_requested_by.is_some(),
                workers: workers.clone(),
            },
            _ => Self {
                observed: false,
                finishing: false,
                workers: BTreeMap::new(),
            },
        }
    }

    fn matches(&self, runner: &RunnerObservation) -> bool {
        match runner {
            RunnerObservation::Observed {
                workers,
                finish_requested_by,
                ..
            } => {
                self.observed
                    && self.finishing == finish_requested_by.is_some()
                    && self.workers == *workers
            }
            _ => !self.observed && !self.finishing && self.workers.is_empty(),
        }
    }
}

struct StreamKeyEntry {
    id: String,
    stream_bytes: u64,
    is_fresh: bool,
    reply_draft: Option<(String, bool)>,
    live_preview: Option<String>,
    live_reasoning: Option<String>,
    live_peer_target: Option<String>,
    live_peer_text: Option<String>,
    live_kind: Option<LivePreviewKind>,
    workcell_model: Option<String>,
    workcell_model_name: Option<String>,
    workcell_execution_surface: Option<String>,
    workcell_execution_transport: Option<String>,
    workcell_failover_reason: Option<String>,
}

fn stream_entry_matches(c: &StreamKeyEntry, lv: &Progress, now_unix: i64) -> bool {
    c.stream_bytes == lv.stream_bytes
        && c.is_fresh == stream_is_fresh(lv, now_unix)
        && match (&c.reply_draft, &lv.reply_draft) {
            (None, None) => true,
            (Some((ct, ctr)), Some(ld)) => ct == &ld.text && *ctr == ld.truncated,
            _ => false,
        }
        && c.live_preview == lv.live_preview
        && c.live_reasoning == lv.live_reasoning
        && c.live_peer_target == lv.live_peer_target
        && c.live_peer_text == lv.live_peer_text
        && c.live_kind == lv.live_kind
        && c.workcell_model == lv.workcell_model
        && c.workcell_model_name == lv.workcell_model_name
        && c.workcell_execution_surface == lv.workcell_execution_surface
        && c.workcell_execution_transport == lv.workcell_execution_transport
        && c.workcell_failover_reason == lv.workcell_failover_reason
}

fn streams_match(
    cached: &[StreamKeyEntry],
    live: &BTreeMap<String, Progress>,
    now_unix: i64,
) -> bool {
    cached.len() == live.len()
        && cached
            .iter()
            .zip(live.iter())
            .all(|(c, (lk, lv))| c.id == *lk && stream_entry_matches(c, lv, now_unix))
}

fn capture_streams(
    streams: &BTreeMap<String, Progress>,
    now_unix: i64,
) -> Vec<StreamKeyEntry> {
    streams
        .iter()
        .map(|(id, p)| StreamKeyEntry {
            id: id.clone(),
            stream_bytes: p.stream_bytes,
            is_fresh: stream_is_fresh(p, now_unix),
            reply_draft: p
                .reply_draft
                .as_ref()
                .map(|d| (d.text.clone(), d.truncated)),
            live_preview: p.live_preview.clone(),
            live_reasoning: p.live_reasoning.clone(),
            live_peer_target: p.live_peer_target.clone(),
            live_peer_text: p.live_peer_text.clone(),
            live_kind: p.live_kind,
            workcell_model: p.workcell_model.clone(),
            workcell_model_name: p.workcell_model_name.clone(),
            workcell_execution_surface: p.workcell_execution_surface.clone(),
            workcell_execution_transport: p.workcell_execution_transport.clone(),
            workcell_failover_reason: p.workcell_failover_reason.clone(),
        })
        .collect()
}

fn parse_workcell_tag(tag: &str) -> Option<(String, String, Option<i64>)> {
    let rest = tag.strip_prefix("workcell:")?;
    let mut parts = rest.splitn(3, ':');
    let tid = parts.next()?.trim();
    let surf = parts.next()?.trim();
    if tid.is_empty() || surf.is_empty() {
        return None;
    }
    let created = parts.next().and_then(|s| s.parse::<i64>().ok());
    Some((tid.to_owned(), surf.to_owned(), created))
}

fn workcell_summary_from_task(task: &data::DelegatedTaskSummary) -> WorkcellSummary {
    let model_id = task
        .effective_model
        .as_deref()
        .or(task.requested_model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let model_name = task
        .effective_model_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let execution_surface = task
        .execution_surface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let execution_transport = task
        .execution_transport
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let failover_reason = task
        .failover_reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let surface_label = compute_workcell_surface_label(
        &task.surface,
        execution_surface.as_deref(),
        execution_transport.as_deref(),
    );
    WorkcellSummary {
        task_id: task.task_id.clone(),
        work: task.work.clone(),
        actor: task.actor.clone(),
        surface: task.surface.clone(),
        execution_surface,
        execution_transport,
        failover_reason,
        surface_label,
        status: task.status.clone(),
        model_id,
        model_name,
        brief_title: task.brief_title.clone(),
        is_active: task.is_active(),
        updated: task.updated,
    }
}

fn overlay_workcell_stream(wc: &mut WorkcellSummary, progress: &Progress) {
    let live_newer = progress.observed_at >= wc.updated;
    if let Some(m) = progress
        .workcell_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if wc.model_id.is_none() || live_newer {
            wc.model_id = Some(m.to_owned());
        }
    }
    if let Some(name) = progress
        .workcell_model_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if wc.model_name.is_none() || live_newer {
            wc.model_name = Some(name.to_owned());
        }
    }
    if let Some(es) = progress
        .workcell_execution_surface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if wc.execution_surface.is_none() || live_newer {
            wc.execution_surface = Some(es.to_owned());
        }
    }
    if let Some(et) = progress
        .workcell_execution_transport
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if wc.execution_transport.is_none() || live_newer {
            wc.execution_transport = Some(et.to_owned());
        }
    }
    if let Some(fr) = progress
        .workcell_failover_reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if wc.failover_reason.is_none() || live_newer {
            wc.failover_reason = Some(fr.to_owned());
        }
    }
    wc.surface_label = compute_workcell_surface_label(
        &wc.surface,
        wc.execution_surface.as_deref(),
        wc.execution_transport.as_deref(),
    );
    if progress.observed_at > wc.updated {
        wc.updated = progress.observed_at;
    }
}

const STALE_STREAM_LIVENESS_SECS: i64 = 30;

fn stream_is_fresh(progress: &Progress, now_unix: i64) -> bool {
    progress.observed_at > 0
        && now_unix.saturating_sub(progress.observed_at) <= STALE_STREAM_LIVENESS_SECS
}

fn stream_quick_summary(
    streams: &BTreeMap<String, Progress>,
    now_unix: i64,
) -> (usize, usize, u64) {
    let mut fresh_count = 0usize;
    let mut total_bytes = 0u64;
    for p in streams.values() {
        if stream_is_fresh(p, now_unix) {
            fresh_count += 1;
        }
        total_bytes = total_bytes.saturating_add(p.stream_bytes);
    }
    (streams.len(), fresh_count, total_bytes)
}

fn collect_active_workcells(
    tasks: &[data::DelegatedTaskSummary],
    streams: &BTreeMap<String, Progress>,
    runner_alive: bool,
    now_unix: i64,
) -> Vec<WorkcellSummary> {
    let mut out: Vec<WorkcellSummary> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();

    for task in tasks.iter().filter(|t| t.is_active()) {
        let mut wc = workcell_summary_from_task(task);
        let stream_key = format!("workcell:{}:{}", task.work, task.actor);
        let matched_stream = if let Some(progress) = streams.get(&stream_key) {
            let tag_matches = progress
                .invocation_tag()
                .and_then(parse_workcell_tag)
                .is_none_or(|(tid, _, _)| tid == task.task_id);
            tag_matches.then_some(progress)
        } else {
            streams.iter().find_map(|(k, progress)| {
                if !k.starts_with("workcell:") {
                    return None;
                }
                progress
                    .invocation_tag()
                    .and_then(parse_workcell_tag)
                    .is_some_and(|(tid, _, _)| tid == task.task_id)
                    .then_some(progress)
            })
        };
        if !runner_alive && !matched_stream.is_some_and(|p| stream_is_fresh(p, now_unix)) {
            continue;
        }
        if let Some(progress) = matched_stream {
            overlay_workcell_stream(&mut wc, progress);
        }
        seen_ids.insert(wc.task_id.clone());
        out.push(wc);
    }

    for (k, progress) in streams {
        let Some(rest) = k.strip_prefix("workcell:") else {
            continue;
        };
        if !runner_alive && !stream_is_fresh(progress, now_unix) {
            continue;
        }
        let Some((work, actor)) = rest.rsplit_once(':') else {
            continue;
        };
        if work.is_empty() || actor.is_empty() {
            continue;
        }
        let meta = progress.invocation_tag().and_then(parse_workcell_tag);
        let (task_id, surface) = match meta {
            Some((tid, surf, _)) => (tid, surf),
            None => (k.clone(), "workcell".to_owned()),
        };
        if seen_ids.contains(&task_id) {
            continue;
        }
        if task_id == *k && out.iter().any(|w| w.work == work && w.actor == actor) {
            continue;
        }
        seen_ids.insert(task_id.clone());
        let model_id = progress
            .workcell_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let model_name = progress
            .workcell_model_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let execution_surface = progress
            .workcell_execution_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let execution_transport = progress
            .workcell_execution_transport
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let failover_reason = progress
            .workcell_failover_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let surface_label = compute_workcell_surface_label(
            &surface,
            execution_surface.as_deref(),
            execution_transport.as_deref(),
        );
        out.push(WorkcellSummary {
            task_id,
            work: work.to_owned(),
            actor: actor.to_owned(),
            surface_label,
            surface,
            execution_surface,
            execution_transport,
            failover_reason,
            status: "running".to_owned(),
            model_id,
            model_name,
            brief_title: None,
            is_active: true,
            updated: progress.observed_at,
        });
    }

    out.sort_by(|a, b| {
        b.updated
            .cmp(&a.updated)
            .then_with(|| a.task_id.cmp(&b.task_id))
    });
    out
}

#[derive(Clone, Debug, Default)]
struct WorkSocialAcc {
    exchange_count: usize,
    /// `(seq, from_id, to_id, explicit_human, preview)` of the latest peer `message` or `reply` in this work.
    latest: Option<(i64, String, String, bool, String)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PackageReviewRecord {
    reference: String,
    delivery: Option<String>,
    reviewer: String,
    verdict: String,
    criterion: String,
    finding: String,
    independent: bool,
}

#[derive(Clone, Debug)]
struct PendingPackageReviewEvent {
    seq: i64,
    work: String,
    actor: String,
    is_persona_actor: bool,
    has_delivery_link: bool,
    has_finding: bool,
    talk_counted: bool,
}

struct PersonRow {
    id: String,
    label: String,
    epoch: u64,
    model: String,
    provider_route: String,
    retired: bool,
    seed: String,
}

struct PersonaBaseCache {
    radar_base: Vec<(String, f32)>,
    sigil_base: Option<[f32; 12]>,
    color: egui::Color32,
}

type PersonaWorkIndex = BTreeMap<String, Arc<BTreeMap<String, usize>>>;
type PersonasBuildResult = (
    SharedPersonas,
    BTreeMap<String, SharedPersonas>,
    PersonaWorkIndex,
);

/// Accumulates the event-derived parts across incremental refreshes and caches
/// the record-derived parts of the last snapshot, so a stream-only change only
/// re-derives `PersonaNow` and decision-only backfill ticks return the cached
/// `Arc<StageModel>` in O(1).
#[derive(Default)]
pub(crate) struct Builder {
    timeline_generation: u64,
    records_generation: u64,
    hydration: HydrationState,
    seed_cursor: Option<i64>,
    oldest_ingested_seq: Option<i64>,
    newest_ingested_seq: Option<i64>,
    timeline: Arc<Timeline>,
    authored: BTreeMap<String, AuthoredAcc>,
    authored_by_work: BTreeMap<(String, String), AuthoredAcc>,
    work_events: BTreeMap<String, WorkEventAcc>,
    work_social: BTreeMap<String, WorkSocialAcc>,
    decline_reasons: BTreeMap<(String, String), (i64, String)>,
    inviter_by_work_persona: BTreeMap<(String, String), (i64, String)>,
    pending_invitation_responses: BTreeMap<(String, String), Vec<(i64, String)>>,
    package_reviews: BTreeMap<String, PackageReviewRecord>,
    delivery_owners: BTreeMap<String, String>,
    pending_package_review_events: BTreeMap<String, Vec<PendingPackageReviewEvent>>,
    talk_counted_reviews: BTreeSet<String>,
    talk: BTreeMap<(Node, Node), (u32, i64)>,
    talk_snippet: BTreeMap<(Node, Node), (i64, String)>,
    talk_by_work: BTreeMap<(String, Node, Node), (u32, i64)>,
    talk_snippet_by_work: BTreeMap<(String, Node, Node), (i64, String)>,
    checks: BTreeMap<String, Vec<DeliveryCheck>>,
    issued: BTreeMap<String, (i64, i64)>,
    appraisal_reason_by_work: BTreeMap<(String, String), (i64, String)>,
    appraisal_reason: BTreeMap<String, (i64, String)>,
    commitment_by_work: BTreeMap<(String, String), (i64, String)>,
    commitment_by_persona: BTreeMap<String, (i64, String)>,
    rejections_by_work: BTreeMap<(String, String), RejectionAcc>,
    work_broadcast_reset_seq: BTreeMap<String, i64>,
    persona_global_reset_seq: BTreeMap<String, i64>,
    global_reset_seq: Option<i64>,
    last_part_turn: BTreeMap<(String, String), u64>,
    last_snapshot_cursor: i64,
    recent_tools: BTreeMap<String, Vec<(i64, String)>>,
    recent_tools_by_work: BTreeMap<(String, String), Vec<(i64, String)>>,
    // Precomputed O(1) recent-event indices (newest seq first).
    recent_dialogue_acc: Vec<i64>,
    recent_dialogue: Arc<Vec<i64>>,
    recent_dialogue_by_work_acc: BTreeMap<String, Vec<i64>>,
    recent_dialogue_by_work: Arc<BTreeMap<String, Vec<i64>>>,
    recent_human_replies_acc: Vec<i64>,
    recent_human_replies: Arc<Vec<i64>>,
    recent_human_replies_by_work_acc: BTreeMap<String, Vec<i64>>,
    recent_human_replies_by_work: Arc<BTreeMap<String, Vec<i64>>>,
    recent_by_persona_acc: BTreeMap<String, Vec<i64>>,
    recent_broadcast_user_messages_by_work_acc: BTreeMap<String, Vec<i64>>,
    broadcast_user_talk_applied: BTreeSet<(i64, String)>,
    recent_by_persona: Arc<BTreeMap<String, Vec<i64>>>,
    recent_by_work_acc: BTreeMap<String, Vec<i64>>,
    recent_by_work: Arc<BTreeMap<String, Vec<i64>>>,
    recent_by_delivery_acc: BTreeMap<String, Vec<i64>>,
    recent_by_delivery: Arc<BTreeMap<String, Vec<i64>>>,
    recent_by_outcome_ref_acc: BTreeMap<String, Vec<i64>>,
    recent_by_outcome_id_acc: BTreeMap<String, Vec<i64>>,
    recent_by_outcome: Arc<BTreeMap<String, Vec<i64>>>,
    // Record-derived, refreshed with each non-backfill snapshot.
    people: Vec<PersonRow>,
    parts_by_persona: BTreeMap<String, Vec<Value>>,
    controls: Vec<Value>,
    recovery: BTreeMap<String, Value>,
    active: Vec<Value>,
    uncertain_calls: Vec<Value>,
    effects: Vec<Value>,
    delegated_tasks: Vec<data::DelegatedTaskSummary>,
    baselines: BTreeMap<String, Evaluation>,
    character_intent: BTreeMap<String, String>,
    evaluations: BTreeMap<String, Evaluation>,
    appraisal_provenance: BTreeMap<(String, String), Value>,
    open_dev_questions_by_persona: BTreeMap<String, usize>,
    proof_badge_by_persona: BTreeMap<String, (String, bool)>,
    homeostasis_rfcs_by_persona: BTreeMap<String, BTreeSet<String>>,
    works: SharedVec<WorkNode>,
    outcomes: SharedVec<OutcomeNode>,
    deliveries: SharedVec<DeliveryNode>,
    edges: SharedVec<Edge>,
    needs: SharedVec<Need>,
    unreviewed_partial_count: usize,
    paused_count: usize,
    workspace_hold_active: bool,
    open_works: BTreeSet<String>,
    work_idx: Arc<BTreeMap<String, usize>>,
    outcome_idx: Arc<BTreeMap<String, usize>>,
    delivery_idx: Arc<BTreeMap<String, usize>>,
    need_idx: Arc<BTreeMap<String, usize>>,
    outcomes_by_owner: BTreeMap<String, Vec<String>>,
    deliveries_by_owner: BTreeMap<String, Vec<String>>,
    peers_by_persona: BTreeMap<String, Vec<PeerLink>>,
    peers_by_work_persona: BTreeMap<(String, String), Vec<PeerLink>>,
    work_last_seq: BTreeMap<String, Option<i64>>,
    open_works_by_persona: BTreeMap<String, Vec<String>>,
    asset_names: BTreeMap<String, String>,
    // Record-derived persona/work projection caches rebuilt during `ingest_records`.
    persona_base_fingerprint: u64,
    persona_base_cache: BTreeMap<String, PersonaBaseCache>,
    work_participants_base: BTreeMap<String, BTreeSet<String>>,
    // Cached output & runner/stream inputs for O(1) no-op and backfill ticks.
    last_runner: Option<RunnerKey>,
    last_stream_summary: (usize, usize, u64),
    last_streams: Vec<StreamKeyEntry>,
    last_model: Option<Arc<StageModel>>,
}

impl Builder {
    /// Fold one refresh in and return the new model. `snapshot` is `None` when
    /// only the runner or the live streams changed.
    pub(crate) fn build(
        &mut self,
        snapshot: Option<&data::Snapshot>,
        runner: &RunnerObservation,
        streams: &BTreeMap<String, Progress>,
    ) -> Arc<StageModel> {
        let now_unix = ai_personas::neural::now();
        let stream_summary = stream_quick_summary(streams, now_unix);
        let runner_unchanged = self
            .last_runner
            .as_ref()
            .is_some_and(|prev| prev.matches(runner));
        let streams_unchanged = stream_summary == self.last_stream_summary
            && streams_match(&self.last_streams, streams, now_unix);
        let runner_alive = matches!(runner, RunnerObservation::Observed { .. });

        let prev_model = if let Some(snap) = snapshot {
            let event_hydration_unchanged = self.hydration.events_complete
                == snap.hydration.events_complete
                && self.hydration.loaded_events == snap.hydration.loaded_events
                && self.hydration.total_events == snap.hydration.total_events
                && self.hydration.oldest_loaded_seq == snap.hydration.oldest_loaded_seq;
            if snap.is_backfill_only
                && snap.older_events.is_empty()
                && snap.events.is_empty()
                && snap.event_seeds.is_none()
                && event_hydration_unchanged
                && runner_unchanged
                && streams_unchanged
            {
                if let Some(cached) = self.last_model.as_ref() {
                    let stale_expiry_needed = !runner_alive
                        && (cached.pulse.live > 0 || !cached.active_workcells.is_empty())
                        && (streams.is_empty()
                            || streams.values().any(|p| !stream_is_fresh(p, now_unix)));
                    if !stale_expiry_needed {
                        self.hydration = snap.hydration.clone();
                        return Arc::clone(cached);
                    }
                }
            }
            // Drop cached model before mutating `self.timeline` so `Arc::get_mut`
            // is not blocked by `Builder`'s own reference.
            self.last_model = None;
            self.hydration = snap.hydration.clone();
            let review_maps_changed = if snap.is_backfill_only {
                false
            } else {
                self.ingest_status_review_maps(snap)
            };
            let ingested = self.ingest_events(snap);
            if ingested > 0 {
                self.timeline_generation = self.timeline_generation.wrapping_add(1);
            }
            if review_maps_changed {
                self.hydrate_pending_package_reviews();
            }
            if snap.is_backfill_only {
                if ingested > 0 {
                    self.rebuild_peers();
                    self.refresh_work_social_stats();
                }
            } else {
                self.ingest_records(snap);
                self.records_generation = self.records_generation.wrapping_add(1);
            }
            None
        } else {
            if runner_unchanged && streams_unchanged {
                if let Some(cached) = self.last_model.as_ref() {
                    let stale_expiry_needed = !runner_alive
                        && (cached.pulse.live > 0 || !cached.active_workcells.is_empty())
                        && (streams.is_empty()
                            || streams.values().any(|p| !stream_is_fresh(p, now_unix)));
                    if !stale_expiry_needed {
                        return Arc::clone(cached);
                    }
                }
            }
            self.last_model.take()
        };
        let active_workcells =
            collect_active_workcells(&self.delegated_tasks, streams, runner_alive, now_unix);
        let active_ids: BTreeSet<&str> = active_workcells
            .iter()
            .map(|wc| wc.task_id.as_str())
            .collect();
        let works_need_workcell_sync = self.works.iter().any(|w| {
            w.delegated_tasks
                .iter()
                .any(|dt| dt.is_active != active_ids.contains(dt.task_id.as_str()))
                || active_workcells.iter().any(|live_wc| {
                    live_wc.work == w.id
                        && match w
                            .delegated_tasks
                            .iter()
                            .find(|dt| dt.task_id == live_wc.task_id)
                        {
                            Some(dt) => {
                                !dt.is_active
                                    || dt.model_id != live_wc.model_id
                                    || dt.model_name != live_wc.model_name
                                    || dt.surface_label != live_wc.surface_label
                                    || dt.execution_surface != live_wc.execution_surface
                                    || dt.execution_transport != live_wc.execution_transport
                                    || dt.failover_reason != live_wc.failover_reason
                            }
                            None => true,
                        }
                })
        });
        if works_need_workcell_sync {
            let mut updated_works: Vec<WorkNode> = self.works.iter().cloned().collect();
            for w in &mut updated_works {
                for dt in &mut w.delegated_tasks {
                    dt.is_active = active_ids.contains(dt.task_id.as_str());
                }
                for live_wc in active_workcells.iter().filter(|a| a.work == w.id) {
                    if let Some(dt) = w
                        .delegated_tasks
                        .iter_mut()
                        .find(|dt| dt.task_id == live_wc.task_id)
                    {
                        dt.is_active = true;
                        dt.model_id = live_wc.model_id.clone();
                        dt.model_name = live_wc.model_name.clone();
                        dt.surface_label = live_wc.surface_label.clone();
                        dt.execution_surface = live_wc.execution_surface.clone();
                        dt.execution_transport = live_wc.execution_transport.clone();
                        dt.failover_reason = live_wc.failover_reason.clone();
                        dt.updated = dt.updated.max(live_wc.updated);
                    } else {
                        w.delegated_tasks.push(live_wc.clone());
                    }
                }
                w.delegated_tasks.sort_by(|a, b| {
                    b.is_active
                        .cmp(&a.is_active)
                        .then_with(|| b.updated.cmp(&a.updated))
                        .then_with(|| a.task_id.cmp(&b.task_id))
                });
            }
            self.works = SharedVec::from_vec(updated_works);
        }
        let (personas, personas_by_work, persona_work_idx) = self.personas_all(
            runner,
            streams,
            &active_workcells,
            prev_model.as_deref(),
            now_unix,
        );
        let mut pulse = Pulse {
            runner: runner_alive,
            finishing: matches!(
                runner,
                RunnerObservation::Observed {
                    finish_requested_by: Some(_),
                    ..
                }
            ),
            control_holds: self.paused_count,
            ..Default::default()
        };
        let mut paused_personas = 0usize;
        for p in &personas {
            match p.state {
                NowState::Thinking => pulse.calls += 1,
                NowState::Acting => pulse.tools += 1,
                NowState::Uncertain => pulse.uncertain += 1,
                NowState::Waiting => pulse.waiting += 1,
                NowState::Ready | NowState::Invited => pulse.ready += 1,
                NowState::Stopped => pulse.stopped += 1,
                NowState::Retired => pulse.retired += 1,
                NowState::Paused | NowState::Canceled => paused_personas += 1,
                NowState::Declined | NowState::Departed | NowState::Idle => pulse.quiet += 1,
            }
            pulse.live += usize::from(p.live);
        }
        pulse.paused = if paused_personas > 0 {
            paused_personas
        } else {
            usize::from(self.workspace_hold_active)
        };
        let mut persona_idx: BTreeMap<String, usize> = BTreeMap::new();
        for (i, p) in personas.iter().enumerate() {
            persona_idx.entry(p.id.clone()).or_insert(i);
        }
        let workspace_route_label = derive_workspace_route_label(&personas);
        let has_rejection_loop = personas.iter().any(|p| {
            p.consecutive_rejections >= 2
                && !matches!(p.state, NowState::Paused | NowState::Canceled)
        });
        let (needs, need_idx) = if has_rejection_loop {
            let mut merged: Vec<Need> = self.needs.iter().cloned().collect();
            for p in &personas {
                if p.consecutive_rejections >= 2
                    && !matches!(p.state, NowState::Paused | NowState::Canceled)
                {
                    merged.push(Need {
                        kind: NeedKind::RejectionLoop {
                            seq: p.last_rejection_seq,
                            count: p.consecutive_rejections,
                        },
                        urgent: true,
                        reference: format!("rejection:{}", p.id),
                        work: p.work.clone(),
                        persona: Some(p.id.clone()),
                        title: format!("{} · {} rejected", p.label, p.consecutive_rejections),
                        detail: p.last_rejection_reason.clone().unwrap_or_else(|| {
                            format!("{} consecutive decisions rejected", p.consecutive_rejections)
                        }),
                        seq: p.last_rejection_seq,
                        action_instructions: None,
                        return_requested: None,
                        request_state: None,
                        claimed_by: None,
                        request_revision: None,
                        request_artifacts: Vec::new(),
                        linked_delivery: None,
                    });
                }
            }
            merged.sort_by_key(|n| (!n.urgent, n.kind.sort_rank(), std::cmp::Reverse(n.seq)));
            let mut idx: BTreeMap<String, usize> = BTreeMap::new();
            for (i, n) in merged.iter().enumerate() {
                idx.entry(n.reference.clone()).or_insert(i);
            }
            (SharedVec::from_vec(merged), Arc::new(idx))
        } else {
            (self.needs.clone(), Arc::clone(&self.need_idx))
        };
        let model = Arc::new(StageModel {
            timeline_generation: self.timeline_generation,
            records_generation: self.records_generation,
            hydration: self.hydration.clone(),
            personas,
            personas_by_work,
            works: self.works.clone(),
            outcomes: self.outcomes.clone(),
            deliveries: self.deliveries.clone(),
            edges: self.edges.clone(),
            needs,
            unreviewed_partial_count: self.unreviewed_partial_count,
            timeline: Arc::clone(&self.timeline),
            recent_dialogue: Arc::clone(&self.recent_dialogue),
            recent_dialogue_by_work: Arc::clone(&self.recent_dialogue_by_work),
            recent_human_replies: Arc::clone(&self.recent_human_replies),
            recent_human_replies_by_work: Arc::clone(&self.recent_human_replies_by_work),
            recent_by_persona: Arc::clone(&self.recent_by_persona),
            recent_by_work: Arc::clone(&self.recent_by_work),
            recent_by_delivery: Arc::clone(&self.recent_by_delivery),
            recent_by_outcome: Arc::clone(&self.recent_by_outcome),
            pulse,
            workspace_route_label,
            active_workcells,
            persona_idx,
            persona_work_idx,
            work_idx: Arc::clone(&self.work_idx),
            outcome_idx: Arc::clone(&self.outcome_idx),
            delivery_idx: Arc::clone(&self.delivery_idx),
            need_idx,
        });
        if !runner_unchanged {
            self.last_runner = Some(RunnerKey::from_observation(runner));
        }
        if !streams_unchanged {
            self.last_stream_summary = stream_summary;
            self.last_streams = capture_streams(streams, now_unix);
        }
        self.last_model = Some(Arc::clone(&model));
        model
    }

    fn record_delivery_check(&mut self, delivery_ref: &str, check: DeliveryCheck) {
        const MAX_CHECKS_PER_DELIVERY: usize = 32;
        let list = self.checks.entry(delivery_ref.to_owned()).or_default();
        if list.len() >= MAX_CHECKS_PER_DELIVERY
            && list.first().is_some_and(|oldest| check.seq <= oldest.seq)
        {
            return;
        }
        match list.binary_search_by_key(&check.seq, |c| c.seq) {
            Ok(_) => {}
            Err(pos) => {
                list.insert(pos, check);
                if list.len() > MAX_CHECKS_PER_DELIVERY {
                    let excess = list.len() - MAX_CHECKS_PER_DELIVERY;
                    list.drain(..excess);
                }
            }
        }
    }

    fn prune_broadcast_user_talk_applied(&mut self) {
        const MAX_BROADCAST_USER_TALK_APPLIED: usize = 256;
        if self.broadcast_user_talk_applied.len() <= MAX_BROADCAST_USER_TALK_APPLIED {
            return;
        }
        if let Some(oldest_seq) = self.timeline.first().map(|e| e.seq) {
            self.broadcast_user_talk_applied = self
                .broadcast_user_talk_applied
                .split_off(&(oldest_seq, String::new()));
        }
    }

    fn record_pending_invitation_response(
        &mut self,
        inv_key: (String, String),
        seq: i64,
        summary: String,
    ) {
        let list = self.pending_invitation_responses.entry(inv_key).or_default();
        list.push((seq, summary));
        if list.len() > MAX_PENDING_INVITATIONS_PER_KEY {
            list.sort_by_key(|(s, _)| *s);
            let excess = list.len() - MAX_PENDING_INVITATIONS_PER_KEY;
            list.drain(..excess);
        }
        if self.pending_invitation_responses.len() > MAX_PENDING_INVITATION_KEYS {
            self.prune_pending_queues();
        }
    }

    fn record_pending_package_review_event(
        &mut self,
        review_ref: String,
        ev: PendingPackageReviewEvent,
    ) {
        let list = self
            .pending_package_review_events
            .entry(review_ref)
            .or_default();
        list.push(ev);
        if list.len() > MAX_PENDING_PACKAGE_REVIEWS_PER_KEY {
            list.sort_by_key(|item| item.seq);
            let excess = list.len() - MAX_PENDING_PACKAGE_REVIEWS_PER_KEY;
            list.drain(..excess);
        }
        if self.pending_package_review_events.len() > MAX_PENDING_PACKAGE_REVIEW_KEYS {
            self.prune_pending_queues();
        }
    }

    fn prune_pending_queues(&mut self) {
        if let Some(oldest_seq) = self.timeline.first().map(|e| e.seq) {
            self.pending_invitation_responses.retain(|_, list| {
                list.retain(|(seq, _)| *seq >= oldest_seq);
                !list.is_empty()
            });
            self.pending_package_review_events.retain(|_, list| {
                list.retain(|ev| ev.seq >= oldest_seq);
                !list.is_empty()
            });
        }
        if self.pending_invitation_responses.len() > MAX_PENDING_INVITATION_KEYS {
            let mut by_age: Vec<(i64, (String, String))> = self
                .pending_invitation_responses
                .iter()
                .map(|(k, v)| {
                    let newest = v.iter().map(|(seq, _)| *seq).max().unwrap_or(i64::MIN);
                    (newest, k.clone())
                })
                .collect();
            by_age.sort_by_key(|(newest, _)| *newest);
            let drop_n = self.pending_invitation_responses.len() - MAX_PENDING_INVITATION_KEYS;
            for (_, k) in by_age.into_iter().take(drop_n) {
                self.pending_invitation_responses.remove(&k);
            }
        }
        if self.pending_package_review_events.len() > MAX_PENDING_PACKAGE_REVIEW_KEYS {
            let mut by_age: Vec<(i64, String)> = self
                .pending_package_review_events
                .iter()
                .map(|(k, v)| {
                    let newest = v.iter().map(|ev| ev.seq).max().unwrap_or(i64::MIN);
                    (newest, k.clone())
                })
                .collect();
            by_age.sort_by_key(|(newest, _)| *newest);
            let drop_n =
                self.pending_package_review_events.len() - MAX_PENDING_PACKAGE_REVIEW_KEYS;
            for (_, k) in by_age.into_iter().take(drop_n) {
                self.pending_package_review_events.remove(&k);
            }
        }
    }

    fn record_delivery_issued(&mut self, delivery_ref: &str, seq: i64, created: i64) {
        self.issued
            .entry(delivery_ref.to_owned())
            .and_modify(|cur| {
                if seq < cur.0 {
                    *cur = (seq, created);
                }
            })
            .or_insert((seq, created));
    }

    fn record_recent_tool_into(trail: &mut Vec<(i64, String)>, seq: i64, tool_name: &str) {
        if trail.len() >= 3 && seq <= trail[0].0 {
            return;
        }
        match trail.binary_search_by_key(&seq, |(q, _)| *q) {
            Ok(_) => return,
            Err(pos) => trail.insert(pos, (seq, tool_name.to_owned())),
        }
        let mut i = 1;
        while i < trail.len() {
            if trail[i - 1].1 == trail[i].1 {
                trail.remove(i - 1);
            } else {
                i += 1;
            }
        }
        while trail.len() > 3 {
            trail.remove(0);
        }
    }

    fn record_recent_tool(&mut self, actor: &str, seq: i64, tool_name: &str) {
        let trail = self.recent_tools.entry(actor.to_owned()).or_default();
        Self::record_recent_tool_into(trail, seq, tool_name);
    }

    fn record_recent_tool_for_work(&mut self, work: &str, actor: &str, seq: i64, tool_name: &str) {
        let trail = self
            .recent_tools_by_work
            .entry((work.to_owned(), actor.to_owned()))
            .or_default();
        Self::record_recent_tool_into(trail, seq, tool_name);
    }

    fn record_peer_talk(
        &mut self,
        work: &str,
        from: Node,
        to: Node,
        seq: i64,
        snippet: Option<&str>,
    ) {
        let key = (from.clone(), to.clone());
        let t = self.talk.entry(key.clone()).or_insert((0, seq));
        t.0 = t.0.saturating_add(1);
        if seq > t.1 {
            t.1 = seq;
        }
        let clipped_snippet = snippet.filter(|s| !s.is_empty()).map(|s| clip(s, 160));
        if let Some(ref clipped) = clipped_snippet {
            if self
                .talk_snippet
                .get(&key)
                .is_none_or(|(prev_seq, _)| seq >= *prev_seq)
            {
                self.talk_snippet.insert(key, (seq, clipped.clone()));
            }
        }
        if !work.is_empty() {
            let work_key = (work.to_owned(), from, to);
            let wt = self.talk_by_work.entry(work_key.clone()).or_insert((0, seq));
            wt.0 = wt.0.saturating_add(1);
            if seq > wt.1 {
                wt.1 = seq;
            }
            if let Some(clipped) = clipped_snippet {
                if self
                    .talk_snippet_by_work
                    .get(&work_key)
                    .is_none_or(|(prev_seq, _)| seq >= *prev_seq)
                {
                    self.talk_snippet_by_work.insert(work_key, (seq, clipped));
                }
            }
        }
    }

    fn upsert_package_review(
        &mut self,
        incoming: PackageReviewRecord,
        prefer_incoming: bool,
    ) -> bool {
        if incoming.reference.is_empty() {
            return false;
        }
        if let Some(existing) = self.package_reviews.get_mut(&incoming.reference) {
            let mut changed = false;
            if incoming.delivery.is_some() && (prefer_incoming || existing.delivery.is_none()) {
                let was_none = existing.delivery.is_none();
                if existing.delivery != incoming.delivery {
                    existing.delivery = incoming.delivery;
                    changed = true;
                }
                if was_none && !incoming.independent && existing.independent {
                    existing.independent = false;
                    changed = true;
                }
            }
            if !incoming.reviewer.is_empty()
                && (prefer_incoming || existing.reviewer.is_empty())
                && existing.reviewer != incoming.reviewer
            {
                existing.reviewer = incoming.reviewer;
                changed = true;
            }
            if !incoming.verdict.is_empty()
                && (prefer_incoming || existing.verdict.is_empty())
                && existing.verdict != incoming.verdict
            {
                existing.verdict = incoming.verdict;
                changed = true;
            }
            if !incoming.criterion.is_empty()
                && (prefer_incoming || existing.criterion.is_empty())
                && existing.criterion != incoming.criterion
            {
                existing.criterion = incoming.criterion;
                changed = true;
            }
            if !incoming.finding.is_empty()
                && (prefer_incoming || existing.finding.is_empty())
                && existing.finding != incoming.finding
            {
                existing.finding = incoming.finding;
                changed = true;
            }
            if prefer_incoming && existing.independent != incoming.independent {
                existing.independent = incoming.independent;
                changed = true;
            }
            changed
        } else {
            self.package_reviews
                .insert(incoming.reference.clone(), incoming);
            true
        }
    }

    fn ingest_status_review_maps(&mut self, snap: &data::Snapshot) -> bool {
        let status = &snap.status;
        let rows = |key: &str| status[key].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let mut changed = false;

        for r in rows("deliveries") {
            let b = &r["body"];
            let reference = handle(r);
            let owner = s(b, "owner").trim();
            if !reference.is_empty()
                && !owner.is_empty()
                && self.delivery_owners.get(&reference).map(String::as_str) != Some(owner)
            {
                self.delivery_owners.insert(reference, owner.to_owned());
                changed = true;
            }
        }

        for r in rows("package_reviews") {
            let b = if r["body"].is_object() { &r["body"] } else { r };
            let Some(reference) = record_handle(r, b) else {
                continue;
            };
            let delivery = non_empty_str(s(&b["subject"], "delivery"))
                .or_else(|| non_empty_str(s(b, "delivery")))
                .or_else(|| non_empty_str(s(b, "reviewed_delivery")))
                .map(str::to_owned);
            let raw_author = non_empty_str(s(b, "author"))
                .or_else(|| non_empty_str(s(b, "reviewer")))
                .unwrap_or("");
            let reviewer = raw_author
                .strip_prefix("operator:")
                .unwrap_or(raw_author)
                .trim()
                .to_owned();
            let verdict = s(b, "verdict").trim().to_owned();
            let criterion = s(b, "criterion").trim().to_owned();
            let finding = non_empty_str(s(b, "finding"))
                .or_else(|| non_empty_str(s(b, "findings")))
                .unwrap_or("")
                .to_owned();
            let independent = b["reviewer_independent"].as_bool().unwrap_or_else(|| {
                if b["author_kind"].as_str() == Some("operator") {
                    true
                } else if let Some(d) = delivery.as_deref() {
                    self.delivery_owners.get(d).map(String::as_str) != Some(reviewer.as_str())
                } else {
                    true
                }
            });
            changed |= self.upsert_package_review(
                PackageReviewRecord {
                    reference,
                    delivery,
                    reviewer,
                    verdict,
                    criterion,
                    finding,
                    independent,
                },
                true,
            );
        }

        if let Some(map) = status["delivery_package_reviews"].as_object() {
            for (delivery_ref, summary) in map {
                let items = summary["items"]
                    .as_array()
                    .or_else(|| summary["reviews"].as_array());
                let Some(items) = items else {
                    continue;
                };
                for (idx, item) in items.iter().enumerate() {
                    let b = if item["body"].is_object() {
                        &item["body"]
                    } else {
                        item
                    };
                    let reference = record_handle(item, b)
                        .unwrap_or_else(|| format!("__delivery_review:{delivery_ref}#{idx}"));
                    let raw_author = non_empty_str(s(b, "author"))
                        .or_else(|| non_empty_str(s(b, "reviewer")))
                        .unwrap_or("");
                    let reviewer = raw_author
                        .strip_prefix("operator:")
                        .unwrap_or(raw_author)
                        .trim()
                        .to_owned();
                    let verdict = s(b, "verdict").trim().to_owned();
                    let criterion = s(b, "criterion").trim().to_owned();
                    let finding = non_empty_str(s(b, "finding"))
                        .or_else(|| non_empty_str(s(b, "findings")))
                        .unwrap_or("")
                        .to_owned();
                    let independent = b["reviewer_independent"].as_bool().unwrap_or_else(|| {
                        if b["author_kind"].as_str() == Some("operator") {
                            true
                        } else {
                            self.delivery_owners.get(delivery_ref).map(String::as_str)
                                != Some(reviewer.as_str())
                        }
                    });
                    changed |= self.upsert_package_review(
                        PackageReviewRecord {
                            reference,
                            delivery: Some(delivery_ref.clone()),
                            reviewer,
                            verdict,
                            criterion,
                            finding,
                            independent,
                        },
                        true,
                    );
                }
            }
        }

        changed
    }

    fn ingest_package_review_event_meta(&mut self, actor: &str, body: &Value) {
        let Some(reference) = body["reference"].as_str().and_then(non_empty_str) else {
            return;
        };
        let delivery = non_empty_str(s(body, "delivery"))
            .or_else(|| non_empty_str(s(body, "reviewed_delivery")))
            .or_else(|| non_empty_str(s(&body["subject"], "delivery")))
            .map(str::to_owned);
        let raw_author = non_empty_str(s(body, "author"))
            .or_else(|| non_empty_str(actor))
            .unwrap_or("");
        let reviewer = raw_author
            .strip_prefix("operator:")
            .unwrap_or(raw_author)
            .trim()
            .to_owned();
        let verdict = s(body, "verdict").trim().to_owned();
        let criterion = s(body, "criterion").trim().to_owned();
        let finding = non_empty_str(s(body, "finding"))
            .or_else(|| non_empty_str(s(body, "findings")))
            .unwrap_or("")
            .to_owned();
        let independent = body["reviewer_independent"].as_bool().unwrap_or_else(|| {
            if raw_author.starts_with("operator:")
                || body["author_kind"].as_str() == Some("operator")
            {
                true
            } else if let Some(d) = delivery.as_deref() {
                self.delivery_owners.get(d).map(String::as_str) != Some(reviewer.as_str())
            } else {
                true
            }
        });
        self.upsert_package_review(
            PackageReviewRecord {
                reference: reference.to_owned(),
                delivery,
                reviewer,
                verdict,
                criterion,
                finding,
                independent,
            },
            false,
        );
    }

    fn hydrate_pending_package_reviews(&mut self) {
        if self.pending_package_review_events.is_empty() {
            return;
        }
        let mut recent_by_delivery_dirty = false;
        let mut timeline_dirty = false;
        let mut newly_counted_talk: Vec<(String, String, String, i64, String)> = Vec::new();
        let mut pending_map = std::mem::take(&mut self.pending_package_review_events);

        for (review_ref, events) in &mut pending_map {
            let Some(rec) = self.package_reviews.get(review_ref).cloned() else {
                continue;
            };
            let delivery_handle = rec
                .delivery
                .as_deref()
                .filter(|d| d.starts_with("delivery:"));
            let delivery_owner = delivery_handle
                .and_then(|d| self.delivery_owners.get(d))
                .cloned();
            let hydrated_full = if !rec.finding.is_empty() {
                Some(clip_paragraphs(
                    &format_package_review_full_text(&rec.verdict, &rec.criterion, &rec.finding),
                    TIMELINE_FULL_TEXT_MAX_CHARS,
                ))
            } else {
                None
            };
            let talk_summary = clip(&format!("Review {} · {}", rec.verdict, rec.criterion), 160);
            for ev in events.iter_mut() {
                let mut entry_changed = false;
                let need_link = !ev.has_delivery_link && delivery_handle.is_some();
                let need_finding = !ev.has_finding && hydrated_full.is_some();
                if need_link || need_finding {
                    let updated = Arc::make_mut(&mut self.timeline).update_by_seq(ev.seq, |e| {
                        let mut changed = false;
                        if need_link {
                            if let Some(d) = delivery_handle {
                                let node = Node::Delivery(d.to_owned());
                                if !e.links.contains(&node) {
                                    e.links.push(node);
                                    changed = true;
                                }
                            }
                        }
                        if need_finding {
                            if let Some(full) = hydrated_full.as_ref() {
                                if !full.is_empty() && e.full_text != *full {
                                    e.full_text = full.clone();
                                    changed = true;
                                }
                            }
                        }
                        changed
                    });
                    if updated {
                        entry_changed = true;
                    }
                    if need_link {
                        if let Some(d) = delivery_handle {
                            let slot = self
                                .recent_by_delivery_acc
                                .entry(d.to_owned())
                                .or_default();
                            recent_by_delivery_dirty |=
                                insert_recent_seq(slot, ev.seq, RECENT_NODE_CAP);
                        }
                        ev.has_delivery_link = true;
                    }
                    if need_finding {
                        ev.has_finding = true;
                    }
                }
                if entry_changed {
                    timeline_dirty = true;
                }
                if !ev.talk_counted && ev.is_persona_actor {
                    if let Some(owner) = delivery_owner.as_deref() {
                        if !owner.is_empty() && owner != ev.actor {
                            if self.talk_counted_reviews.insert(review_ref.clone()) {
                                newly_counted_talk.push((
                                    ev.work.clone(),
                                    ev.actor.clone(),
                                    owner.to_owned(),
                                    ev.seq,
                                    talk_summary.clone(),
                                ));
                            }
                            ev.talk_counted = true;
                        }
                    }
                }
            }
            events.retain(|ev| {
                !ev.has_delivery_link
                    || !ev.has_finding
                    || (ev.is_persona_actor && !ev.talk_counted)
            });
        }
        pending_map.retain(|_, events| !events.is_empty());
        self.pending_package_review_events = pending_map;

        for (work_id, from_id, to_id, seq, summary) in newly_counted_talk {
            self.record_peer_talk(
                &work_id,
                Node::Persona(from_id),
                Node::Persona(to_id),
                seq,
                Some(summary.as_str()),
            );
        }
        if recent_by_delivery_dirty {
            self.recent_by_delivery = Arc::new(self.recent_by_delivery_acc.clone());
        }
        if timeline_dirty {
            self.timeline_generation = self.timeline_generation.wrapping_add(1);
        }
    }

    fn refresh_work_social_stats(&mut self) {
        if self.works.is_empty() {
            return;
        }
        let mut changed = false;
        let mut updated: Vec<WorkNode> = self.works.iter().cloned().collect();
        for w in &mut updated {
            if let Some(acc) = self.work_social.get(&w.id) {
                let latest =
                    format_social_exchange(&w.kind, acc, &self.people, &self.asset_names);
                if w.social_exchange_count != acc.exchange_count
                    || w.latest_social_exchange != latest
                {
                    w.social_exchange_count = acc.exchange_count;
                    w.latest_social_exchange = latest;
                    changed = true;
                }
            }
            for (pid, reason) in &mut w.declined_members {
                if reason.is_empty() {
                    if let Some((_, r)) = self.decline_reasons.get(&(w.id.clone(), pid.clone())) {
                        if !r.is_empty() {
                            *reason = r.clone();
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            self.works = SharedVec::from_vec(updated);
        }
    }

    fn ingest_single_event(
        &mut self,
        seq: i64,
        event: &Value,
        dirty: &mut RecentDirty,
    ) -> Arc<Entry> {
        let (work, actor, kind) = (s(event, "work"), s(event, "actor"), s(event, "kind"));
        let target = match kind {
            "request_message_sent" | "request_review_sent" => s(&event["body"], "to"),
            _ => s(event, "target"),
        };
        let created = event["created"].as_i64().unwrap_or(0);
        let outcome = &event["tool_outcome"];
        let file_path = outcome["file_path"]
            .as_str()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned);
        let file_reference = outcome["file_reference"]
            .as_str()
            .or_else(|| outcome["pdf"].as_str())
            .or_else(|| outcome["captured_zip"].as_str())
            .or_else(|| outcome["page_image"].as_str())
            .or_else(|| outcome["retrieved_object"].as_str())
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned);
        let quiet_tool =
            kind == "tool_result" && s(&event["body"], "tool").starts_with("persona.");
        if kind == "package_review" {
            self.ingest_package_review_event_meta(actor, &event["body"]);
        }
        let entry = Entry {
            seq,
            created,
            work: work.to_owned(),
            actor: actor.to_owned(),
            target: target.to_owned(),
            kind: kind.to_owned(),
            kind_group: classify_kind(kind),
            summary: summarize(event),
            full_text: full_text(event, &self.package_reviews),
            links: links(event, &self.package_reviews),
            file_path,
            file_reference,
            quiet_tool,
        };
        if !work.is_empty() && matches!(kind, "message" | "reply" | "invitation_response") {
            let social = self.work_social.entry(work.to_owned()).or_default();
            social.exchange_count += 1;
            if matches!(kind, "message" | "reply")
                && !actor.is_empty()
                && !actor.eq_ignore_ascii_case("user")
                && actor != "runtime"
                && !entry.summary.is_empty()
                && social
                    .latest
                    .as_ref()
                    .is_none_or(|(prev_seq, _, _, _, _)| seq >= *prev_seq)
            {
                let reply_to = s(&event["body"], "reply_to").trim();
                let explicit_human = (kind == "message" && target.eq_ignore_ascii_case("user"))
                    || reply_to.eq_ignore_ascii_case("user");
                social.latest = Some((
                    seq,
                    actor.to_owned(),
                    target.to_owned(),
                    explicit_human,
                    clip(&entry.summary, 160),
                ));
            }
        }
        if kind == "invitation_response"
            && event["body"]["accept"] == false
            && !work.is_empty()
            && !actor.is_empty()
        {
            if let Some(reason) = event["body"]["reason"].as_str().and_then(non_empty_str) {
                let key = (work.to_owned(), actor.to_owned());
                if self
                    .decline_reasons
                    .get(&key)
                    .is_none_or(|(prev_seq, _)| seq >= *prev_seq)
                {
                    self.decline_reasons.insert(key, (seq, clip(reason, 200)));
                }
            }
        }
        if kind == "invitation"
            && !work.is_empty()
            && !actor.is_empty()
            && !actor.eq_ignore_ascii_case("user")
            && actor != "runtime"
            && !event["invocation"].is_null()
            && !target.is_empty()
            && target != "*"
            && target != actor
        {
            let inv_key = (work.to_owned(), target.to_owned());
            if self
                .inviter_by_work_persona
                .get(&inv_key)
                .is_none_or(|(prev_seq, _)| seq >= *prev_seq)
            {
                self.inviter_by_work_persona
                    .insert(inv_key.clone(), (seq, actor.to_owned()));
            }
            if let Some(pending) = self.pending_invitation_responses.remove(&inv_key) {
                for (resp_seq, resp_summary) in pending {
                    self.record_peer_talk(
                        work,
                        Node::Persona(target.to_owned()),
                        Node::Persona(actor.to_owned()),
                        resp_seq,
                        Some(resp_summary.as_str()),
                    );
                }
            }
        }
        if kind == "invitation_response" && event["body"]["accept"] == true && !actor.is_empty() {
            let body = &event["body"];
            let raw_commit = body["commitment"]
                .as_str()
                .and_then(|r| authentic_stance_text(r, 240))
                .or_else(|| {
                    body["reason"]
                        .as_str()
                        .and_then(|r| authentic_stance_text(r, 240))
                });
            if let Some(clipped) = raw_commit {
                if !work.is_empty() {
                    let key = (work.to_owned(), actor.to_owned());
                    if self
                        .commitment_by_work
                        .get(&key)
                        .is_none_or(|(prev_seq, _)| seq > *prev_seq)
                    {
                        self.commitment_by_work.insert(key, (seq, clipped.clone()));
                    }
                }
                if self
                    .commitment_by_persona
                    .get(actor)
                    .is_none_or(|(prev_seq, _)| seq > *prev_seq)
                {
                    self.commitment_by_persona
                        .insert(actor.to_owned(), (seq, clipped));
                }
            }
        } else if kind == "commitment_changed" && !actor.is_empty() {
            if let Some(clipped) = event["body"]["commitment"]
                .as_str()
                .and_then(|r| authentic_stance_text(r, 240))
            {
                if !work.is_empty() {
                    let key = (work.to_owned(), actor.to_owned());
                    if self
                        .commitment_by_work
                        .get(&key)
                        .is_none_or(|(prev_seq, _)| seq > *prev_seq)
                    {
                        self.commitment_by_work.insert(key, (seq, clipped.clone()));
                    }
                }
                if self
                    .commitment_by_persona
                    .get(actor)
                    .is_none_or(|(prev_seq, _)| seq > *prev_seq)
                {
                    self.commitment_by_persona
                        .insert(actor.to_owned(), (seq, clipped));
                }
            }
        }
        self.work_events
            .entry(entry.work.clone())
            .or_default()
            .observe(seq, self.seed_cursor);
        if !event["invocation"].is_null() && kind != "appraisal_selected" {
            let meaningful_summary = (!entry.is_quiet()
                && !is_internal_bookkeeping_event_kind(kind)
                && !is_runtime_bookkeeping_text(&entry.summary))
            .then_some(entry.summary.as_str());
            self.authored
                .entry(entry.actor.clone())
                .or_default()
                .observe(seq, created, meaningful_summary);
            if !entry.work.is_empty() {
                self.authored_by_work
                    .entry((entry.work.clone(), entry.actor.clone()))
                    .or_default()
                    .observe(seq, created, meaningful_summary);
            }
        }
        if kind == "decision_rejected" && !work.is_empty() && !target.is_empty() && target != "*" {
            let blocked_by_reset = self.global_reset_seq.is_some_and(|r| seq <= r)
                || self
                    .work_broadcast_reset_seq
                    .get(work)
                    .is_some_and(|&r| seq <= r)
                || self
                    .persona_global_reset_seq
                    .get(target)
                    .is_some_and(|&r| seq <= r);
            if !blocked_by_reset {
                let reason = event["body"]["reason"]
                    .as_str()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .map(|r| clip(r, 240));
                self.rejections_by_work
                    .entry((work.to_owned(), target.to_owned()))
                    .or_default()
                    .observe_rejection(seq, reason);
            }
        } else if matches!(
            kind,
            "user_message" | "explicit_resume" | "requirements_amended" | "user_acceptance"
        ) || (kind == "control_changed"
            && actor != "runtime"
            && event["body"]["state"] == "running")
        {
            if target == "*" {
                if !work.is_empty() {
                    self.work_broadcast_reset_seq
                        .entry(work.to_owned())
                        .and_modify(|cur| *cur = (*cur).max(seq))
                        .or_insert(seq);
                    for ((w, _), acc) in &mut self.rejections_by_work {
                        if w == work {
                            acc.observe_reset(seq);
                        }
                    }
                } else {
                    if self.global_reset_seq.is_none_or(|r| seq > r) {
                        self.global_reset_seq = Some(seq);
                    }
                    for acc in self.rejections_by_work.values_mut() {
                        acc.observe_reset(seq);
                    }
                }
            } else if !target.is_empty() {
                if !work.is_empty() {
                    self.rejections_by_work
                        .entry((work.to_owned(), target.to_owned()))
                        .or_default()
                        .observe_reset(seq);
                } else {
                    self.persona_global_reset_seq
                        .entry(target.to_owned())
                        .and_modify(|cur| *cur = (*cur).max(seq))
                        .or_insert(seq);
                    for ((_, p), acc) in &mut self.rejections_by_work {
                        if p == target {
                            acc.observe_reset(seq);
                        }
                    }
                }
            }
        } else if !event["invocation"].is_null()
            && !work.is_empty()
            && !actor.is_empty()
            && actor != "runtime"
            && !matches!(
                kind,
                "appraisal_selected"
                    | "decision_rejected"
                    | "provider_failure"
                    | "runner_failure"
                    | "inference_recovery_scheduled"
                    | "context_recovery_scheduled"
                    | "output_recovery_scheduled"
                    | "recovered_invocation"
                    | "uncertain_effect"
                    | "character_input_unverified"
            )
        {
            self.rejections_by_work
                .entry((work.to_owned(), actor.to_owned()))
                .or_default()
                .observe_reset(seq);
        }
        if kind == "appraisal_selected" {
            let is_baseline_reset = event["body"]["method"]
                .as_str()
                .is_some_and(|m| m.eq_ignore_ascii_case("baseline"));
            if !is_baseline_reset {
                if let Some(clipped) = event["body"]["reason"]
                    .as_str()
                    .and_then(|r| authentic_stance_text(r, 240))
                {
                    if !work.is_empty() && !actor.is_empty() {
                        let key = (work.to_owned(), actor.to_owned());
                        if self
                            .appraisal_reason_by_work
                            .get(&key)
                            .is_none_or(|(prev_seq, _)| seq > *prev_seq)
                        {
                            self.appraisal_reason_by_work
                                .insert(key, (seq, clipped.clone()));
                        }
                    }
                    if !actor.is_empty()
                        && self
                            .appraisal_reason
                            .get(actor)
                            .is_none_or(|(prev_seq, _)| seq > *prev_seq)
                    {
                        self.appraisal_reason
                            .insert(actor.to_owned(), (seq, clipped));
                    }
                }
            }
        }
        if kind == "tool_result" && !actor.is_empty() {
            let tool_name = s(&event["body"], "tool");
            if !tool_name.is_empty() && !tool_name.starts_with("persona.") {
                self.record_recent_tool(actor, seq, tool_name);
                if !work.is_empty() {
                    self.record_recent_tool_for_work(work, actor, seq, tool_name);
                }
            }
        }
        let from = if actor.eq_ignore_ascii_case("user")
            || (event["invocation"].is_null() && kind == "user_message")
        {
            Some(Node::User)
        } else if !event["invocation"].is_null() {
            Some(Node::Persona(actor.to_owned()))
        } else {
            None
        };
        let mut to = match target {
            t if t.eq_ignore_ascii_case("user") => Some(Node::User),
            "" | "*" => None,
            t if t == actor => None,
            t => Some(Node::Persona(t.to_owned())),
        };
        if kind == "invitation_response" && to.is_none() && !work.is_empty() && !actor.is_empty() {
            let inv_key = (work.to_owned(), actor.to_owned());
            if let Some((_, inviter)) = self.inviter_by_work_persona.get(&inv_key) {
                if inviter != actor {
                    to = Some(Node::Persona(inviter.clone()));
                }
            } else if matches!(from, Some(Node::Persona(_))) {
                self.record_pending_invitation_response(inv_key, seq, entry.summary.clone());
            }
        }
        if kind == "package_review" {
            let review_ref = event["body"]["reference"].as_str().and_then(non_empty_str);
            if to.is_none() {
                let delivery_ref = event["body"]["delivery"]
                    .as_str()
                    .and_then(non_empty_str)
                    .or_else(|| {
                        event["body"]["reviewed_delivery"]
                            .as_str()
                            .and_then(non_empty_str)
                    })
                    .or_else(|| {
                        event["body"]["subject"]["delivery"]
                            .as_str()
                            .and_then(non_empty_str)
                    })
                    .or_else(|| {
                        review_ref
                            .and_then(|r| self.package_reviews.get(r))
                            .and_then(|rec| rec.delivery.as_deref())
                    });
                if let Some(owner) = delivery_ref
                    .and_then(|d| self.delivery_owners.get(d))
                    .filter(|o| !o.is_empty() && o.as_str() != actor)
                {
                    to = Some(Node::Persona(owner.clone()));
                }
            }
            if let Some(r) = review_ref {
                let has_delivery_link = entry.links.iter().any(|n| matches!(n, Node::Delivery(_)));
                let has_finding = event["body"]["finding"]
                    .as_str()
                    .or_else(|| event["body"]["findings"].as_str())
                    .and_then(non_empty_str)
                    .is_some()
                    || self
                        .package_reviews
                        .get(r)
                        .is_some_and(|rec| !rec.finding.is_empty());
                let is_persona_actor = matches!(from, Some(Node::Persona(_)));
                let mut talk_counted = false;
                if is_persona_actor && to.is_some() {
                    if !self.talk_counted_reviews.insert(r.to_owned()) {
                        to = None;
                    }
                    talk_counted = true;
                }
                if !has_delivery_link || !has_finding || (is_persona_actor && !talk_counted) {
                    self.record_pending_package_review_event(
                        r.to_owned(),
                        PendingPackageReviewEvent {
                            seq,
                            work: work.to_owned(),
                            actor: actor.to_owned(),
                            is_persona_actor,
                            has_delivery_link,
                            has_finding,
                            talk_counted,
                        },
                    );
                }
            }
        }
        if matches!(
            kind,
            "message"
                | "reply"
                | "user_message"
                | "invitation"
                | "invitation_response"
                | "contribution_proposal"
                | "delivery"
                | "asset_feedback"
                | "package_review"
        ) {
            let snippet = matches!(
                kind,
                "message"
                    | "reply"
                    | "user_message"
                    | "invitation_response"
                    | "contribution_proposal"
                    | "package_review"
            )
            .then_some(entry.summary.as_str());
            match (from, to) {
                (Some(from), Some(to)) => {
                    self.record_peer_talk(work, from, to, seq, snippet);
                }
                (Some(from), None)
                    if kind == "user_message" && target == "*" && !work.is_empty() =>
                {
                    if let Some(&idx) = self.work_idx.get(work) {
                        let members: Vec<String> = self
                            .works
                            .get(idx)
                            .map(|w| w.members.clone())
                            .unwrap_or_default();
                        for member in members {
                            if self
                                .broadcast_user_talk_applied
                                .insert((seq, member.clone()))
                            {
                                self.record_peer_talk(
                                    work,
                                    from.clone(),
                                    Node::Persona(member),
                                    seq,
                                    snippet,
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if kind == "delivery_check" {
            let body = &event["body"];
            if let Some(d) = body["delivery"].as_str() {
                self.record_delivery_check(
                    d,
                    DeliveryCheck {
                        seq,
                        passed: check_passed(body),
                        purpose: clip(s(body, "purpose"), 180),
                        program: s(body, "program").to_owned(),
                    },
                );
            }
        }
        if kind == "delivery" {
            if let Some(r) = event["body"]["reference"].as_str() {
                self.record_delivery_issued(r, seq, created);
            }
        }
        if kind == "homeostasis.proposal" {
            let target_actor = event["body"]["actor"]
                .as_str()
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .unwrap_or(actor);
            if !target_actor.is_empty() {
                let rfc_key = event["body"]["rfc_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("seq-{seq}"));
                self.homeostasis_rfcs_by_persona
                    .entry(target_actor.to_owned())
                    .or_default()
                    .insert(rfc_key);
            }
        }
        if !entry.is_quiet() {
            if entry.kind_group == EntryKind::Dialogue {
                dirty.dialogue |=
                    insert_recent_seq(&mut self.recent_dialogue_acc, seq, RECENT_DIALOGUE_CAP);
                if !entry.work.is_empty() {
                    let slot = self
                        .recent_dialogue_by_work_acc
                        .entry(entry.work.clone())
                        .or_default();
                    dirty.dialogue_by_work |= insert_recent_seq(slot, seq, RECENT_DIALOGUE_CAP);
                }
            }
            if entry.is_human_reply() {
                dirty.human_replies |= insert_recent_seq(
                    &mut self.recent_human_replies_acc,
                    seq,
                    RECENT_HUMAN_REPLY_CAP,
                );
                if !entry.work.is_empty() {
                    let slot = self
                        .recent_human_replies_by_work_acc
                        .entry(entry.work.clone())
                        .or_default();
                    dirty.human_replies_by_work |=
                        insert_recent_seq(slot, seq, RECENT_HUMAN_REPLY_CAP);
                }
            }
            if !entry.work.is_empty() {
                let slot = self
                    .recent_by_work_acc
                    .entry(entry.work.clone())
                    .or_default();
                dirty.by_work |= insert_recent_seq(slot, seq, RECENT_NODE_CAP);
            }
            if !entry.actor.is_empty() && entry.actor != "*" {
                let slot = self
                    .recent_by_persona_acc
                    .entry(entry.actor.clone())
                    .or_default();
                dirty.by_persona |= insert_recent_seq(slot, seq, RECENT_NODE_CAP);
            }
            if !entry.target.is_empty() && entry.target != "*" && entry.target != entry.actor {
                let slot = self
                    .recent_by_persona_acc
                    .entry(entry.target.clone())
                    .or_default();
                dirty.by_persona |= insert_recent_seq(slot, seq, RECENT_NODE_CAP);
            } else if entry.kind == "user_message"
                && entry.target == "*"
                && !entry.work.is_empty()
            {
                let slot = self
                    .recent_broadcast_user_messages_by_work_acc
                    .entry(entry.work.clone())
                    .or_default();
                dirty.by_persona |= insert_recent_seq(slot, seq, RECENT_NODE_CAP);
            }
            for link in &entry.links {
                match link {
                    Node::Persona(pid) => {
                        let slot = self.recent_by_persona_acc.entry(pid.clone()).or_default();
                        dirty.by_persona |= insert_recent_seq(slot, seq, RECENT_NODE_CAP);
                    }
                    Node::Delivery(r) => {
                        let slot = self.recent_by_delivery_acc.entry(r.clone()).or_default();
                        dirty.by_delivery |= insert_recent_seq(slot, seq, RECENT_NODE_CAP);
                    }
                    Node::Outcome(r) => {
                        let slot = self
                            .recent_by_outcome_ref_acc
                            .entry(r.clone())
                            .or_default();
                        dirty.by_outcome |= insert_recent_seq(slot, seq, RECENT_NODE_CAP);
                        if let Some(oid) = outcome_base_id(r) {
                            let id_slot = self
                                .recent_by_outcome_id_acc
                                .entry(oid.to_owned())
                                .or_default();
                            dirty.by_outcome |= insert_recent_seq(id_slot, seq, RECENT_NODE_CAP);
                        }
                    }
                    Node::Work(_) | Node::User => {}
                }
            }
            if entry.summary.contains("outcome:") || entry.full_text.contains("outcome:") {
                let ref_source = if entry.full_text.contains("outcome:") {
                    &entry.full_text
                } else {
                    &entry.summary
                };
                for r in extract_summary_outcome_refs(ref_source) {
                    let slot = self
                        .recent_by_outcome_ref_acc
                        .entry(r.to_owned())
                        .or_default();
                    dirty.by_outcome |= insert_recent_seq(slot, seq, RECENT_NODE_CAP);
                    if let Some(oid) = outcome_base_id(r) {
                        let id_slot = self
                            .recent_by_outcome_id_acc
                            .entry(oid.to_owned())
                            .or_default();
                        dirty.by_outcome |= insert_recent_seq(id_slot, seq, RECENT_NODE_CAP);
                    }
                }
            }
        }
        Arc::new(entry)
    }

    fn rebuild_recent_by_persona(&mut self) {
        if self.recent_broadcast_user_messages_by_work_acc.is_empty() {
            self.recent_by_persona = Arc::new(self.recent_by_persona_acc.clone());
            return;
        }
        let mut map = self.recent_by_persona_acc.clone();
        for w in &self.works {
            if let Some(seqs) = self.recent_broadcast_user_messages_by_work_acc.get(&w.id) {
                for member in &w.members {
                    let slot = map.entry(member.clone()).or_default();
                    for &seq in seqs {
                        insert_recent_seq(slot, seq, RECENT_NODE_CAP);
                    }
                }
            }
        }
        self.recent_by_persona = Arc::new(map);
    }

    fn rebuild_recent_by_outcome(&mut self) {
        let mut map = self.recent_by_outcome_ref_acc.clone();
        for (oid, seqs) in &self.recent_by_outcome_id_acc {
            let slot = map.entry(oid.clone()).or_default();
            for &seq in seqs {
                insert_recent_seq(slot, seq, RECENT_NODE_CAP);
            }
        }
        for o in &self.outcomes {
            if let Some(seqs) = self.recent_by_outcome_id_acc.get(&o.id) {
                let slot = map.entry(o.reference.clone()).or_default();
                for &seq in seqs {
                    insert_recent_seq(slot, seq, RECENT_NODE_CAP);
                }
            }
        }
        self.recent_by_outcome = Arc::new(map);
    }

    fn rebuild_peers(&mut self) {
        let mut peer_acc: BTreeMap<&str, BTreeMap<&str, PeerAcc<'_>>> = BTreeMap::new();
        for (key, &(count, last_seq)) in &self.talk {
            if let (Node::Persona(a), Node::Persona(b)) = key {
                if a != b {
                    let snip = self.talk_snippet.get(key).map(|(seq, s)| (*seq, s.as_str()));
                    // Outbound from `a` to `b`.
                    {
                        let slot = peer_acc
                            .entry(a.as_str())
                            .or_default()
                            .entry(b.as_str())
                            .or_insert_with(|| PeerAcc {
                                last_seq: i64::MIN,
                                ..Default::default()
                            });
                        slot.count = slot.count.saturating_add(count);
                        slot.sent_count = slot.sent_count.saturating_add(count);
                        if last_seq > slot.last_seq {
                            slot.last_seq = last_seq;
                        }
                        if let Some((snip_seq, text)) = snip {
                            if slot
                                .last_snippet
                                .is_none_or(|(prev_seq, _)| snip_seq >= prev_seq)
                            {
                                slot.last_snippet = Some((snip_seq, text));
                            }
                            if slot
                                .last_outbound
                                .is_none_or(|(prev_seq, _)| snip_seq >= prev_seq)
                            {
                                slot.last_outbound = Some((snip_seq, text));
                            }
                        }
                    }
                    // Inbound to `b` from `a`.
                    {
                        let slot = peer_acc
                            .entry(b.as_str())
                            .or_default()
                            .entry(a.as_str())
                            .or_insert_with(|| PeerAcc {
                                last_seq: i64::MIN,
                                ..Default::default()
                            });
                        slot.count = slot.count.saturating_add(count);
                        slot.recv_count = slot.recv_count.saturating_add(count);
                        if last_seq > slot.last_seq {
                            slot.last_seq = last_seq;
                        }
                        if let Some((snip_seq, text)) = snip {
                            if slot
                                .last_snippet
                                .is_none_or(|(prev_seq, _)| snip_seq >= prev_seq)
                            {
                                slot.last_snippet = Some((snip_seq, text));
                            }
                        }
                    }
                }
            }
        }
        self.peers_by_persona = peer_acc
            .into_iter()
            .map(|(me, map)| {
                let mut peers: Vec<PeerLink> = map
                    .into_iter()
                    .map(|(peer, acc)| PeerLink {
                        peer: peer.to_owned(),
                        count: acc.count,
                        last_seq: acc.last_seq,
                        last_snippet: acc.last_snippet.map(|(_, s)| s.to_owned()),
                        sent_count: acc.sent_count,
                        recv_count: acc.recv_count,
                        last_outbound: acc.last_outbound.map(|(_, s)| s.to_owned()),
                    })
                    .collect();
                peers.sort_by(|a, b| {
                    b.count
                        .cmp(&a.count)
                        .then_with(|| b.last_seq.cmp(&a.last_seq))
                        .then_with(|| a.peer.cmp(&b.peer))
                });
                (me.to_owned(), peers)
            })
            .collect();
        let mut work_peer_acc: BTreeMap<(&str, &str), BTreeMap<&str, PeerAcc<'_>>> =
            BTreeMap::new();
        for (key, &(count, last_seq)) in &self.talk_by_work {
            let (work_id, from, to) = key;
            if let (Node::Persona(a), Node::Persona(b)) = (from, to) {
                if a != b {
                    let snip = self
                        .talk_snippet_by_work
                        .get(key)
                        .map(|(seq, s)| (*seq, s.as_str()));
                    {
                        let slot = work_peer_acc
                            .entry((work_id.as_str(), a.as_str()))
                            .or_default()
                            .entry(b.as_str())
                            .or_insert_with(|| PeerAcc {
                                last_seq: i64::MIN,
                                ..Default::default()
                            });
                        slot.count = slot.count.saturating_add(count);
                        slot.sent_count = slot.sent_count.saturating_add(count);
                        if last_seq > slot.last_seq {
                            slot.last_seq = last_seq;
                        }
                        if let Some((snip_seq, text)) = snip {
                            if slot
                                .last_snippet
                                .is_none_or(|(prev_seq, _)| snip_seq >= prev_seq)
                            {
                                slot.last_snippet = Some((snip_seq, text));
                            }
                            if slot
                                .last_outbound
                                .is_none_or(|(prev_seq, _)| snip_seq >= prev_seq)
                            {
                                slot.last_outbound = Some((snip_seq, text));
                            }
                        }
                    }
                    {
                        let slot = work_peer_acc
                            .entry((work_id.as_str(), b.as_str()))
                            .or_default()
                            .entry(a.as_str())
                            .or_insert_with(|| PeerAcc {
                                last_seq: i64::MIN,
                                ..Default::default()
                            });
                        slot.count = slot.count.saturating_add(count);
                        slot.recv_count = slot.recv_count.saturating_add(count);
                        if last_seq > slot.last_seq {
                            slot.last_seq = last_seq;
                        }
                        if let Some((snip_seq, text)) = snip {
                            if slot
                                .last_snippet
                                .is_none_or(|(prev_seq, _)| snip_seq >= prev_seq)
                            {
                                slot.last_snippet = Some((snip_seq, text));
                            }
                        }
                    }
                }
            }
        }
        self.peers_by_work_persona = work_peer_acc
            .into_iter()
            .map(|((work_id, me), map)| {
                let mut peers: Vec<PeerLink> = map
                    .into_iter()
                    .map(|(peer, acc)| PeerLink {
                        peer: peer.to_owned(),
                        count: acc.count,
                        last_seq: acc.last_seq,
                        last_snippet: acc.last_snippet.map(|(_, s)| s.to_owned()),
                        sent_count: acc.sent_count,
                        recv_count: acc.recv_count,
                        last_outbound: acc.last_outbound.map(|(_, s)| s.to_owned()),
                    })
                    .collect();
                peers.sort_by(|a, b| {
                    b.count
                        .cmp(&a.count)
                        .then_with(|| b.last_seq.cmp(&a.last_seq))
                        .then_with(|| a.peer.cmp(&b.peer))
                });
                ((work_id.to_owned(), me.to_owned()), peers)
            })
            .collect();
    }

    fn ingest_events(&mut self, snapshot: &data::Snapshot) -> usize {
        // Phase-0 seeds: exact aggregates & delivery issue/check metadata across full history.
        if let Some(seeds) = snapshot.event_seeds.as_ref() {
            self.seed_cursor = Some(
                self.seed_cursor
                    .map_or(snapshot.cursor, |c| c.max(snapshot.cursor)),
            );
            for (work, &(count, max_seq, _)) in &seeds.work_agg {
                self.work_events
                    .entry(work.clone())
                    .or_default()
                    .seed(count, max_seq);
            }
            for (actor, &(_, max_seq, max_created)) in &seeds.actor_agg {
                self.authored
                    .entry(actor.clone())
                    .or_default()
                    .seed(max_seq, max_created);
            }
            for event in &seeds.delivery_events {
                let Some(seq) = event["event"].as_i64() else {
                    continue;
                };
                let created = event["created"].as_i64().unwrap_or(0);
                match s(event, "kind") {
                    "delivery_check" => {
                        let body = &event["body"];
                        if let Some(d) = body["delivery"].as_str() {
                            self.record_delivery_check(
                                d,
                                DeliveryCheck {
                                    seq,
                                    passed: check_passed(body),
                                    purpose: clip(s(body, "purpose"), 180),
                                    program: s(body, "program").to_owned(),
                                },
                            );
                        }
                    }
                    "delivery" => {
                        if let Some(r) = event["body"]["reference"].as_str() {
                            self.record_delivery_issued(r, seq, created);
                        }
                    }
                    _ => {}
                }
            }
        }

        if snapshot.older_events.is_empty() && snapshot.events.is_empty() {
            return 0;
        }

        let first_loaded = self
            .oldest_ingested_seq
            .unwrap_or_else(|| self.timeline.first().map_or(i64::MAX, |e| e.seq));
        let older_raw = collect_sorted_events(&snapshot.older_events, |q| q < first_loaded);
        let last_loaded = self.newest_ingested_seq.unwrap_or_else(|| {
            self.timeline.last().map_or_else(
                || older_raw.last().map_or(i64::MIN, |(q, _)| *q),
                |e| e.seq,
            )
        });
        let newer_raw = collect_sorted_events(&snapshot.events, |q| q > last_loaded);

        if older_raw.is_empty() && newer_raw.is_empty() {
            return 0;
        }

        let mut dirty = RecentDirty::default();
        let mut prepended = Vec::with_capacity(older_raw.len());
        for (seq, event) in older_raw {
            prepended.push(self.ingest_single_event(seq, event, &mut dirty));
        }
        let mut appended = Vec::with_capacity(newer_raw.len());
        for (seq, event) in newer_raw {
            appended.push(self.ingest_single_event(seq, event, &mut dirty));
        }

        let count = prepended.len() + appended.len();
        if count == 0 {
            return 0;
        }

        if let Some(first) = prepended.first().or_else(|| appended.first()) {
            self.oldest_ingested_seq = Some(
                self.oldest_ingested_seq
                    .map_or(first.seq, |cur| cur.min(first.seq)),
            );
        }
        if let Some(last) = appended.last().or_else(|| prepended.last()) {
            self.newest_ingested_seq = Some(
                self.newest_ingested_seq
                    .map_or(last.seq, |cur| cur.max(last.seq)),
            );
        }

        if dirty.dialogue {
            self.recent_dialogue = Arc::new(self.recent_dialogue_acc.clone());
        }
        if dirty.dialogue_by_work {
            self.recent_dialogue_by_work = Arc::new(self.recent_dialogue_by_work_acc.clone());
        }
        if dirty.human_replies {
            self.recent_human_replies = Arc::new(self.recent_human_replies_acc.clone());
        }
        if dirty.human_replies_by_work {
            self.recent_human_replies_by_work =
                Arc::new(self.recent_human_replies_by_work_acc.clone());
        }
        if dirty.by_persona {
            self.rebuild_recent_by_persona();
        }
        if dirty.by_work {
            self.recent_by_work = Arc::new(self.recent_by_work_acc.clone());
        }
        if dirty.by_delivery {
            self.recent_by_delivery = Arc::new(self.recent_by_delivery_acc.clone());
        }
        if dirty.by_outcome {
            self.rebuild_recent_by_outcome();
        }

        Arc::make_mut(&mut self.timeline).prepend_and_append(prepended, appended);
        self.prune_broadcast_user_talk_applied();
        self.prune_pending_queues();
        count
    }

    fn ingest_records(&mut self, snap: &data::Snapshot) {
        let status = &snap.status;
        let rows = |key: &str| status[key].as_array().map(Vec::as_slice).unwrap_or(&[]);
        self.people = rows("personas")
            .iter()
            .map(|p| &p["body"])
            .filter(|b| !s(b, "id").is_empty())
            .map(|b| {
                let id = s(b, "id");
                let label = b["label"]
                    .as_str()
                    .filter(|l| !l.trim().is_empty())
                    .unwrap_or(id);
                let model = b["provider"]["model"]
                    .as_str()
                    .map(str::trim)
                    .unwrap_or("");
                let provider_route = provider_route_label(&b["provider"]);
                let retired = b["lifecycle"].as_str() == Some("retired") || b["retired"] == true;
                PersonRow {
                    id: id.to_owned(),
                    label: label.to_owned(),
                    epoch: b["epoch"].as_u64().unwrap_or(0),
                    model: model.to_owned(),
                    provider_route,
                    retired,
                    seed: s(b, "seed").to_owned(),
                }
            })
            .collect();
        // Keep canonical persona ordering strictly deterministic across snapshots so
        // Stage cards and Bottom Dock cards never jump positions mid-stream.
        self.people.sort_by(|a, b| {
            a.retired
                .cmp(&b.retired)
                .then_with(|| a.label.to_ascii_lowercase().cmp(&b.label.to_ascii_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        let persona_rank: BTreeMap<&str, usize> = self
            .people
            .iter()
            .enumerate()
            .map(|(idx, row)| (row.id.as_str(), idx))
            .collect();
        let mut parts_by_persona: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut members: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        let mut invited_members: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        let mut declined_members: BTreeMap<&str, Vec<(String, String)>> = BTreeMap::new();
        for r in rows("participation") {
            let b = &r["body"];
            let persona = s(b, "persona");
            let work = s(b, "work");
            if !work.is_empty() && !persona.is_empty() {
                // `participation.cursor` only advances inside `operations::adopt` when an
                // ordinary turn is accepted (including `reply: null` tool/wait/stop turns
                // that emit no immediate event), always covering every prior rejection.
                let key = (work.to_owned(), persona.to_owned());
                let part_cursor = b["cursor"].as_i64().unwrap_or(0);
                let part_turn = b["turn"].as_u64().unwrap_or(0);
                if part_cursor > 0 {
                    self.rejections_by_work
                        .entry(key.clone())
                        .or_default()
                        .observe_reset(part_cursor);
                } else if self
                    .last_part_turn
                    .get(&key)
                    .is_some_and(|&prev| part_turn > prev)
                    && self.last_snapshot_cursor > 0
                {
                    self.rejections_by_work
                        .entry(key.clone())
                        .or_default()
                        .observe_reset(self.last_snapshot_cursor);
                }
                self.last_part_turn.insert(key, part_turn);
            }
            if !work.is_empty() && !persona.is_empty() {
                if b["declined"] == true {
                    let why = b["decline_reason"]
                        .as_str()
                        .or_else(|| b["declined_reason"].as_str())
                        .or_else(|| {
                            self.decline_reasons
                                .get(&(work.to_owned(), persona.to_owned()))
                                .map(|(_, r)| r.as_str())
                        })
                        .or_else(|| b["continuation"]["reason"].as_str())
                        .and_then(non_empty_str)
                        .map(|r| clip(r, 200))
                        .unwrap_or_default();
                    let list = declined_members.entry(work).or_default();
                    if !list.iter().any(|(pid, _)| pid == persona) {
                        list.push((persona.to_owned(), why));
                    }
                } else if b["departure"].is_null() && b["closed_by_activity"].is_null() {
                    if b["accepted"] == true {
                        let list = members.entry(work).or_default();
                        if !list.iter().any(|pid| pid == persona) {
                            list.push(persona.to_owned());
                        }
                    } else {
                        let list = invited_members.entry(work).or_default();
                        if !list.iter().any(|pid| pid == persona) {
                            list.push(persona.to_owned());
                        }
                    }
                }
            }
            if !persona.is_empty() {
                parts_by_persona
                    .entry(persona.to_owned())
                    .or_default()
                    .push(b.clone());
            }
        }
        self.last_snapshot_cursor = self.last_snapshot_cursor.max(snap.cursor);
        self.parts_by_persona = parts_by_persona;
        self.controls = rows("controls")
            .iter()
            .filter(|c| c["state"] != "running" && !s(c, "scope").starts_with("job:"))
            .cloned()
            .collect();
        self.recovery = snap.inference_recovery.clone();
        self.active = snap.active.clone();
        self.uncertain_calls = snap.uncertain_calls.clone();
        self.effects = snap.active_effects.clone();
        self.delegated_tasks = snap.delegated_tasks.clone();
        self.baselines = snap
            .characters
            .iter()
            .map(|(id, ch)| (id.clone(), ch.baseline.clone()))
            .collect();
        self.character_intent = snap
            .characters
            .iter()
            .filter_map(|(id, ch)| {
                authentic_stance_text(&ch.model.intent, 240).map(|intent| (id.clone(), intent))
            })
            .collect();
        self.evaluations = snap.evaluations.clone();
        self.appraisal_provenance = snap.appraisal_provenance.clone();

        // Compact maturity & open-question summary per persona for Drawer Living Mind cue.
        let mut open_dev_questions_by_persona: BTreeMap<String, usize> = BTreeMap::new();
        let mut regressed_follow_up_epochs: BTreeSet<(String, u64)> = BTreeSet::new();
        let mut supported_follow_up_epochs: BTreeSet<(String, u64)> = BTreeSet::new();
        for q in rows("development") {
            let b = &q["body"];
            let owner = s(b, "owner");
            if owner.is_empty() {
                continue;
            }
            let disp = b["interpretation"]["disposition"].as_str().unwrap_or("");
            if !matches!(disp, "closed" | "closed_no_change" | "no_change" | "rejected") {
                *open_dev_questions_by_persona
                    .entry(owner.to_owned())
                    .or_insert(0) += 1;
            }
            for fu in b["follow_ups"].as_array().into_iter().flatten() {
                let fu_disp = fu["disposition"].as_str().unwrap_or("");
                let fu_ep = fu["observation"]["numerical_comparison"]["epoch"]
                    .as_u64()
                    .or_else(|| fu["observation"]["epoch"].as_u64())
                    .or_else(|| fu["epoch"].as_u64());
                if let Some(ep) = fu_ep.filter(|&e| e > 1) {
                    if matches!(fu_disp, "regressed" | "refuted" | "contrary") {
                        regressed_follow_up_epochs.insert((owner.to_owned(), ep));
                    } else if matches!(fu_disp, "supported" | "confirmed" | "consistent")
                        && fu["observation"]["numerical_comparison"]["numerical_change"] != false
                    {
                        supported_follow_up_epochs.insert((owner.to_owned(), ep));
                    }
                }
            }
        }
        let mut adoptions_by_owner_epoch: BTreeMap<(String, u64), &Value> = BTreeMap::new();
        let mut e1_numerical_by_owner: BTreeMap<String, String> = BTreeMap::new();
        for rec in rows("adoptions") {
            let b = if rec.get("body").is_some_and(Value::is_object) {
                &rec["body"]
            } else {
                rec
            };
            let owner = s(b, "owner");
            let Some(ep) = b["epoch"].as_u64() else {
                continue;
            };
            if owner.is_empty() {
                continue;
            }
            if ep == 1 {
                if let Some(num) = b["numerical_digest"]
                    .as_str()
                    .or_else(|| b["numerical"].as_str())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    e1_numerical_by_owner.insert(owner.to_owned(), num.to_owned());
                }
            }
            adoptions_by_owner_epoch.insert((owner.to_owned(), ep), b);
        }
        let mut proof_badge_by_persona: BTreeMap<String, (String, bool)> = BTreeMap::new();
        for row in &self.people {
            if row.epoch <= 1 {
                continue;
            }
            let key = (row.id.clone(), row.epoch);
            let active_num = snap
                .characters
                .get(&row.id)
                .map(|c| c.numerical.as_str());
            let matches_e1 = active_num
                .zip(e1_numerical_by_owner.get(&row.id).map(String::as_str))
                .is_some_and(|(a, b)| a == b);
            let cue = if let Some(ad) = adoptions_by_owner_epoch.get(&key) {
                let transition = ad["transition"].as_str().unwrap_or("");
                let status = ad["status"].as_str().unwrap_or("");
                let restored_from = ad["restored_from_epoch"].as_u64();
                if transition == "rollback" && (restored_from == Some(1) || matches_e1) {
                    (format!("E{} · Restored E1", row.epoch), false)
                } else if status == "regressed"
                    || status == "rolled_back"
                    || regressed_follow_up_epochs.contains(&key)
                {
                    ("Regressed".to_owned(), true)
                } else if status == "supported" || supported_follow_up_epochs.contains(&key) {
                    ("R5 · Craft Evidenced".to_owned(), false)
                } else if ad["numerical_change"].as_bool() == Some(false) || matches_e1 {
                    (format!("E{} · No weight shift", row.epoch), false)
                } else if transition == "rollback" {
                    match restored_from {
                        Some(anc) => (format!("E{} · Restored E{anc}", row.epoch), false),
                        None => (format!("E{} · Rollback", row.epoch), false),
                    }
                } else {
                    (format!("E{} · Under observation", row.epoch), false)
                }
            } else if matches_e1 {
                (format!("E{} · Restored E1", row.epoch), false)
            } else if regressed_follow_up_epochs.contains(&key) {
                ("Regressed".to_owned(), true)
            } else if supported_follow_up_epochs.contains(&key) {
                ("R5 · Craft Evidenced".to_owned(), false)
            } else {
                (format!("E{} · Active", row.epoch), false)
            };
            proof_badge_by_persona.insert(row.id.clone(), cue);
        }
        self.open_dev_questions_by_persona = open_dev_questions_by_persona;
        self.proof_badge_by_persona = proof_badge_by_persona;

        // Outcomes.
        let ownership = &status["outcome_ownership"];
        let mut outcomes: Vec<OutcomeNode> = rows("outcomes")
            .iter()
            .map(|r| {
                let b = &r["body"];
                let reference = handle(r);
                let id = s(&r["reference"], "id").to_owned();
                let description = s(b, "description").to_owned();
                let ownership_state = s(&ownership[&reference], "state").to_owned();
                OutcomeNode {
                    short_title: outcome_short_title(&description),
                    reference,
                    id,
                    work: s(b, "work").to_owned(),
                    owner: s(b, "owner").to_owned(),
                    description,
                    state: s(b, "state").to_owned(),
                    ownership_state,
                    remaining: b["remaining"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(|t| clip(t, 160))
                        .collect(),
                    artifacts: b["artifacts"].as_array().map_or(0, Vec::len),
                }
            })
            .filter(|o| !o.id.is_empty())
            .collect();
        outcomes.sort_by(|a, b| {
            outcome_is_withdrawn(a)
                .cmp(&outcome_is_withdrawn(b))
                .then_with(|| outcome_is_complete(a).cmp(&outcome_is_complete(b)))
                .then_with(|| a.work.cmp(&b.work))
                .then_with(|| a.id.cmp(&b.id))
        });

        // Asset lookup for delivery/request artifact resolution & handle sanitization.
        let mut asset_names: BTreeMap<String, String> = BTreeMap::new();
        let asset_meta: AssetMetaMap<'_> = snap
            .assets
                .iter()
                .filter_map(|a| {
                    let r = s(a, "reference");
                    if r.is_empty() {
                        return None;
                    }
                    let path = s(&a["body"], "path");
                    if !path.is_empty() {
                        let fname = path
                            .rsplit('/')
                            .next()
                            .filter(|n| !n.is_empty())
                            .unwrap_or(path);
                        asset_names.insert(r.to_owned(), fname.to_owned());
                        if let Some(bare) = r.strip_prefix("asset:") {
                            asset_names.insert(bare.to_owned(), fname.to_owned());
                            if let Some((base, _)) = bare.rsplit_once('@') {
                                asset_names
                                    .entry(base.to_owned())
                                    .or_insert_with(|| fname.to_owned());
                            }
                        }
                        if let Some((base, _)) = r.rsplit_once('@') {
                            asset_names
                                .entry(base.to_owned())
                                .or_insert_with(|| fname.to_owned());
                        }
                    }
                    let blob = a["body"]["blob"]
                        .as_str()
                        .map(str::trim)
                        .filter(|b| !b.is_empty());
                    Some((
                        r,
                        (
                            path,
                            a["size"].as_u64(),
                            s(a, "media"),
                            a["revision"].as_u64(),
                            blob,
                        ),
                    ))
                })
                .collect();
        self.asset_names = asset_names;

        // Deliveries.
        let reviews = &status["delivery_reviews"];
        let mut acceptance_fallback: BTreeMap<&str, (Option<bool>, usize)> = BTreeMap::new();
        for acc in rows("acceptances") {
            let ab = if acc["body"].is_object() {
                &acc["body"]
            } else {
                acc
            };
            let dref = s(ab, "delivery");
            if dref.is_empty() {
                continue;
            }
            let entry = acceptance_fallback.entry(dref).or_insert((None, 0));
            entry.1 = entry.1.saturating_add(1);
            if let Some(v) = ab["accepted"].as_bool() {
                entry.0 = Some(v);
            }
        }
        let package_reviews = &status["delivery_package_reviews"];
        let mandates = &status["delivery_mandates"];
        let mut peer_reviews_by_delivery: BTreeMap<&str, Vec<&PackageReviewRecord>> =
            BTreeMap::new();
        for rec in self.package_reviews.values() {
            if !rec.independent {
                continue;
            }
            if let Some(del) = rec.delivery.as_deref() {
                peer_reviews_by_delivery.entry(del).or_default().push(rec);
            }
        }
        let mut deliveries: Vec<DeliveryNode> = rows("deliveries")
            .iter()
            .map(|r| {
                let b = &r["body"];
                let reference = handle(r);
                let review = &reviews[&reference];
                let pkg_review = &package_reviews[&reference];
                let peer_count = |key: &str| {
                    usize::try_from(pkg_review[key].as_u64().unwrap_or(0)).unwrap_or(usize::MAX)
                };
                let peer_supported = peer_count("supported");
                let peer_concern = peer_count("concern");
                let peer_inconclusive = peer_count("inconclusive");
                let mut seen_review_refs: BTreeSet<&str> = BTreeSet::new();
                let mut review_recs: Vec<&PackageReviewRecord> = Vec::new();
                if let Some(list) = peer_reviews_by_delivery.get(reference.as_str()) {
                    for &rec in list {
                        if seen_review_refs.insert(rec.reference.as_str()) {
                            review_recs.push(rec);
                        }
                    }
                }
                let cited_reviews = &b["reviews"];
                for cited in cited_reviews.as_str().into_iter().chain(
                    cited_reviews
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str),
                ) {
                    if let Some(rec) = self.package_reviews.get(cited) {
                        if rec.independent && seen_review_refs.insert(rec.reference.as_str()) {
                            review_recs.push(rec);
                        }
                    }
                }
                review_recs.sort_by(|a, b| {
                    let rank = |v: &str| match v.trim().to_ascii_lowercase().as_str() {
                        "concern" | "concerning" => 0u8,
                        "inconclusive" => 1u8,
                        "supported" => 2u8,
                        _ => 3u8,
                    };
                    rank(&a.verdict)
                        .cmp(&rank(&b.verdict))
                        .then_with(|| a.reviewer.cmp(&b.reviewer))
                        .then_with(|| a.reference.cmp(&b.reference))
                });
                let peer_review_items: Vec<(String, String, String, String)> = review_recs
                    .into_iter()
                    .map(|rec| {
                        (
                            rec.reviewer.clone(),
                            rec.verdict.clone(),
                            clip(&rec.criterion, 160),
                            clip_paragraphs(&rec.finding, 1800),
                        )
                    })
                    .collect();
                let checks_list = self.checks.get(&reference).cloned().unwrap_or_default();
                let checks = checks_list.len();
                let checks_passed = checks_list.iter().filter(|c| c.passed).count();
                let checks_failed = checks_list.iter().filter(|c| !c.passed).count();
                let (issued_seq, issued_created) = self
                    .issued
                    .get(&reference)
                    .map_or((None, None), |&(q, c)| (Some(q), Some(c)));
                let fallback_acc = acceptance_fallback.get(reference.as_str()).copied();
                let accepted = review["accepted"]
                    .as_bool()
                    .or_else(|| fallback_acc.and_then(|(v, _)| v))
                    .or_else(|| (b["user_accepted"] == true).then_some(true));
                let reviewed = review["decision_count"].as_u64().unwrap_or(0) > 0
                    || fallback_acc.is_some_and(|(_, cnt)| cnt > 0)
                    || accepted.is_some();
                let mandate = b["mandate"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                    .or_else(|| mandates[&reference]["delivered_under"].as_str())
                    .unwrap_or("")
                    .to_owned();
                let artifacts: Vec<DeliveryArtifact> = b["artifacts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|href| resolve_delivery_artifact(href, &asset_meta))
                    .collect();
                DeliveryNode {
                    work: s(b, "work").to_owned(),
                    owner: s(b, "owner").to_owned(),
                    title: clip(b["title"].as_str().unwrap_or("Untitled delivery"), 160),
                    scope: s(b, "scope").to_owned(),
                    supported_use: clip_paragraphs(s(b, "supported_use"), 2000),
                    mandate,
                    artifacts,
                    remaining: b["remaining"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(|t| clip(t, 160))
                        .collect(),
                    accepted,
                    reviewed,
                    checks,
                    checks_passed,
                    checks_failed,
                    checks_list,
                    peer_supported,
                    peer_concern,
                    peer_inconclusive,
                    peer_review_items,
                    issued_seq,
                    issued_created,
                    reference,
                }
            })
            .collect();
        drop(peer_reviews_by_delivery);
        deliveries.sort_by_key(|d| std::cmp::Reverse(d.issued_seq));

        // Needs.
        let mut requests_by_work: BTreeMap<String, usize> = BTreeMap::new();
        let mut needs = Vec::new();
        for r in rows("human_requests") {
            let b = &r["body"];
            let raw_state = s(b, "state");
            if !matches!(raw_state, "open" | "in_progress") {
                continue;
            }
            let work = s(b, "work");
            *requests_by_work.entry(work.to_owned()).or_default() += 1;
            let persona = ["requester", "persona", "author", "from", "owner"]
                .iter()
                .map(|k| s(b, k))
                .find(|v| !v.is_empty())
                .map(str::to_owned);
            let title_str = ["title", "summary", "question", "request", "text", "need"]
                .iter()
                .find_map(|k| b[*k].as_str().filter(|t| !t.trim().is_empty()))
                .unwrap_or("Request for you");
            let action_instructions = b["action"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            let return_requested = b["return_requested"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            let claimed_by = b["claimed_by"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            let request_state = Some(match raw_state {
                "open" => "Open".to_owned(),
                "in_progress" => "Claimed".to_owned(),
                other => title(other),
            });
            let request_revision = r["reference"]["revision"].as_i64();
            let request_artifacts: Vec<DeliveryArtifact> = b["artifacts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|href| resolve_delivery_artifact(href, &asset_meta))
                .collect();
            let linked_delivery = b["field_packet"]["delivery"]
                .as_str()
                .or_else(|| {
                    b["deliveries"]
                        .as_array()
                        .and_then(|arr| arr.first())
                        .and_then(Value::as_str)
                })
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(str::to_owned);
            let detail_src = [
                "action",
                "detail",
                "reason",
                "context",
                "description",
                "return_requested",
            ]
            .iter()
            .find_map(|k| b[*k].as_str().filter(|t| !t.trim().is_empty()))
            .unwrap_or("");
            needs.push(Need {
                kind: NeedKind::Request,
                urgent: true,
                reference: handle(r),
                work: (!work.is_empty()).then(|| work.to_owned()),
                persona,
                title: clip(title_str, 120),
                detail: clip(detail_src, 240),
                seq: b["updated"].as_i64(),
                action_instructions,
                return_requested,
                request_state,
                claimed_by,
                request_revision,
                request_artifacts,
                linked_delivery,
            });
        }
        for c in &self.controls {
            let scope = s(c, "scope");
            let summary = c["last_failed_call"]["summary"]
                .as_str()
                .unwrap_or(s(c, "reason"));
            needs.push(Need {
                kind: NeedKind::Paused,
                urgent: true,
                reference: scope.to_owned(),
                work: scope.strip_prefix("work:").map(str::to_owned),
                persona: scope.strip_prefix("persona:").map(str::to_owned),
                title: format!("{} {}", scope.replace(':', " "), s(c, "state")),
                detail: clip(summary, 200),
                seq: None,
                action_instructions: None,
                return_requested: None,
                request_state: None,
                claimed_by: None,
                request_revision: None,
                request_artifacts: Vec::new(),
                linked_delivery: None,
            });
        }
        for e in self.effects.iter().filter(|e| s(e, "state") == "uncertain") {
            let eff_id = s(e, "id");
            let tool_name = s(e, "tool");
            let target_str = s(e, "target");
            let title = if !tool_name.is_empty() && !target_str.is_empty() {
                clip(&format!("{tool_name} · {}", short_tool_target(target_str)), 120)
            } else if !tool_name.is_empty() {
                clip(tool_name, 120)
            } else {
                "Uncertain tool outcome".to_owned()
            };
            let work = s(e, "work");
            let actor = s(e, "actor");
            needs.push(Need {
                kind: NeedKind::UncertainEffect,
                urgent: true,
                reference: if eff_id.is_empty() {
                    format!("uncertain_effect:{work}/{actor}/{tool_name}")
                } else {
                    eff_id.to_owned()
                },
                work: (!work.is_empty()).then(|| work.to_owned()),
                persona: (!actor.is_empty()).then(|| actor.to_owned()),
                title,
                detail: "Outbox tool outcome is uncertain; verify before re-running.".to_owned(),
                seq: None,
                action_instructions: None,
                return_requested: None,
                request_state: None,
                claimed_by: None,
                request_revision: None,
                request_artifacts: Vec::new(),
                linked_delivery: None,
            });
        }
        for c in &self.uncertain_calls {
            let cid = s(c, "id");
            let work = s(c, "work");
            let actor = s(c, "actor");
            needs.push(Need {
                kind: NeedKind::UncertainEffect,
                urgent: true,
                reference: if cid.is_empty() {
                    format!("uncertain_call:{work}/{actor}")
                } else {
                    cid.to_owned()
                },
                work: (!work.is_empty()).then(|| work.to_owned()),
                persona: (!actor.is_empty()).then(|| actor.to_owned()),
                title: "Interrupted model call".to_owned(),
                detail: "Model invocation left in uncertain state; recovery inspection needed."
                    .to_owned(),
                seq: None,
                action_instructions: None,
                return_requested: None,
                request_state: None,
                claimed_by: None,
                request_revision: None,
                request_artifacts: Vec::new(),
                linked_delivery: None,
            });
        }
        let open_work_ids_set: BTreeSet<&str> = rows("work")
            .iter()
            .filter(|r| s(&r["body"], "phase") == "open")
            .map(|r| s(&r["body"], "id"))
            .filter(|id| !id.is_empty())
            .collect();
        for o in &outcomes {
            if !outcome_is_withdrawn(o)
                && !outcome_is_complete(o)
                && (o.ownership_state == "unowned" || o.owner.is_empty())
                && open_work_ids_set.contains(o.work.as_str())
            {
                needs.push(Need {
                    kind: NeedKind::UnownedOutcome,
                    urgent: true,
                    reference: o.reference.clone(),
                    work: Some(o.work.clone()),
                    persona: None,
                    title: o.short_title.clone(),
                    detail: clip(&o.description, 200),
                    seq: None,
                    action_instructions: None,
                    return_requested: None,
                    request_state: None,
                    claimed_by: None,
                    request_revision: None,
                    request_artifacts: Vec::new(),
                    linked_delivery: None,
                });
            }
        }
        for d in deliveries.iter().filter(|d| d.is_unreviewed()) {
            let urgent = matches!(d.scope.as_str(), "complete" | "claimed_complete");
            needs.push(Need {
                kind: NeedKind::Review,
                urgent,
                reference: d.reference.clone(),
                work: Some(d.work.clone()),
                persona: Some(d.owner.clone()),
                title: d.title.clone(),
                detail: format!(
                    "{} · {} artifacts · {} remaining",
                    d.scope.replace('_', " "),
                    d.artifacts.len(),
                    d.remaining.len()
                ),
                seq: d.issued_seq,
                action_instructions: None,
                return_requested: None,
                request_state: None,
                claimed_by: None,
                request_revision: None,
                request_artifacts: Vec::new(),
                linked_delivery: None,
            });
        }
        needs.sort_by_key(|n| (!n.urgent, n.kind.sort_rank(), std::cmp::Reverse(n.seq)));
        let mut need_idx: BTreeMap<String, usize> = BTreeMap::new();
        for (i, n) in needs.iter().enumerate() {
            need_idx.entry(n.reference.clone()).or_insert(i);
        }

        // Single-pass outcome and delivery grouping for works, owners, and indices.
        let mut outcomes_by_work: BTreeMap<&str, (Vec<String>, usize, usize, usize)> =
            BTreeMap::new();
        let mut outcomes_by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut outcome_idx: BTreeMap<String, usize> = BTreeMap::new();
        for (i, o) in outcomes.iter().enumerate() {
            outcome_idx.entry(o.reference.clone()).or_insert(i);
            outcome_idx.entry(o.id.clone()).or_insert(i);
            let slot = outcomes_by_work.entry(o.work.as_str()).or_default();
            slot.0.push(o.reference.clone());
            if !outcome_is_withdrawn(o) {
                slot.2 += 1;
                if outcome_is_complete(o) {
                    slot.1 += 1;
                } else if o.ownership_state == "unowned" || o.owner.is_empty() {
                    slot.3 += 1;
                }
            }
            if !o.owner.is_empty() {
                outcomes_by_owner
                    .entry(o.owner.clone())
                    .or_default()
                    .push(o.reference.clone());
            }
        }
        #[derive(Default)]
        struct WorkDeliveryTally {
            refs: Vec<String>,
            verified: usize,
            issues: usize,
            accepted: usize,
        }
        let mut deliveries_by_work: BTreeMap<&str, WorkDeliveryTally> = BTreeMap::new();
        let mut deliveries_by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut delivery_idx: BTreeMap<String, usize> = BTreeMap::new();
        for (i, d) in deliveries.iter().enumerate() {
            delivery_idx.entry(d.reference.clone()).or_insert(i);
            let slot = deliveries_by_work.entry(d.work.as_str()).or_default();
            slot.refs.push(d.reference.clone());
            if d.checks > 0 && d.checks_failed == 0 && d.accepted != Some(false) {
                slot.verified += 1;
            }
            if d.has_issue() {
                slot.issues += 1;
            }
            if d.accepted == Some(true) {
                slot.accepted += 1;
            }
            if !d.owner.is_empty() {
                deliveries_by_owner
                    .entry(d.owner.clone())
                    .or_default()
                    .push(d.reference.clone());
            }
        }

        // Standing agreements and position counts (O(N) single-pass grouping).
        #[derive(Default)]
        struct AgreementPositionTally<'a> {
            endorsed: usize,
            dissented: usize,
            withdrew: usize,
            endorsed_personas: BTreeSet<&'a str>,
            positions_by_persona: BTreeMap<&'a str, (i64, &'a str)>,
        }
        type WorkAgreementRow<'a> = (Option<&'a str>, BTreeSet<&'a str>, AgreementSummary);

        let mut agreement_positions: BTreeMap<&str, AgreementPositionTally<'_>> = BTreeMap::new();
        for r in rows("agreement_positions") {
            let b = &r["body"];
            let agreement_ref = s(b, "agreement");
            if agreement_ref.is_empty() {
                continue;
            }
            let pos = s(b, "position");
            let rev = r["reference"]["revision"].as_i64().unwrap_or(0);
            let counts = agreement_positions.entry(agreement_ref).or_default();
            match pos {
                "endorse" => {
                    counts.endorsed += 1;
                    if b["author"]["kind"] == "persona" {
                        let author_id = s(&b["author"], "id");
                        if !author_id.is_empty() {
                            counts.endorsed_personas.insert(author_id);
                        }
                    }
                }
                "dissent" => counts.dissented += 1,
                "withdraw" => counts.withdrew += 1,
                _ => {}
            }
            if matches!(pos, "endorse" | "dissent" | "withdraw") {
                let persona_id = if b["author"]["kind"] == "persona" {
                    s(&b["author"], "id")
                } else if b["author"]["kind"].is_null() {
                    b["author"].as_str().unwrap_or("")
                } else {
                    ""
                };
                if !persona_id.is_empty() {
                    let slot = counts
                        .positions_by_persona
                        .entry(persona_id)
                        .or_insert((i64::MIN, pos));
                    if rev >= slot.0 {
                        *slot = (rev, pos);
                    }
                }
            }
        }
        let mut agreements_by_work: BTreeMap<&str, Vec<WorkAgreementRow<'_>>> = BTreeMap::new();
        for r in rows("agreements") {
            let ref_obj = &r["reference"];
            let id = s(ref_obj, "id");
            let Some(rev) = ref_obj["revision"].as_i64() else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            let b = &r["body"];
            let work = s(b, "work");
            if work.is_empty() {
                continue;
            }
            let reference = format!("agreement:{id}@{rev}");
            let AgreementPositionTally {
                endorsed,
                dissented,
                withdrew,
                endorsed_personas,
                positions_by_persona,
            } = agreement_positions
                .remove(reference.as_str())
                .unwrap_or_default();
            let mut member_positions: Vec<(String, String)> = positions_by_persona
                .into_iter()
                .map(|(pid, (_, pos))| (pid.to_owned(), pos.to_owned()))
                .collect();
            member_positions.sort_by(|(a_id, a_pos), (b_id, b_pos)| {
                let rank = |p: &str| match p {
                    "endorse" => 0u8,
                    "dissent" => 1u8,
                    _ => 2u8,
                };
                rank(a_pos).cmp(&rank(b_pos)).then_with(|| a_id.cmp(b_id))
            });
            let title_str = b["title"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("Untitled agreement")
                .to_owned();
            let scope = s(b, "scope").trim().to_owned();
            let author = b["author"]["id"]
                .as_str()
                .or_else(|| b["author"].as_str())
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if b["author"]["kind"].as_str() == Some("operator") {
                        "user".to_owned()
                    } else {
                        String::new()
                    }
                });
            agreements_by_work.entry(work).or_default().push((
                b["brief"].as_str(),
                endorsed_personas,
                AgreementSummary {
                    reference,
                    title: title_str,
                    scope,
                    author,
                    endorsed,
                    dissented,
                    withdrew,
                    participants: 0,
                    current_brief: false,
                    status: ai_personas::neural::agreements::Status::Open,
                    member_positions,
                },
            ));
        }
        drop(agreement_positions);

        let mut delegated_by_work: BTreeMap<&str, Vec<WorkcellSummary>> = BTreeMap::new();
        for task in &snap.delegated_tasks {
            if !task.work.is_empty() {
                delegated_by_work
                    .entry(task.work.as_str())
                    .or_default()
                    .push(workcell_summary_from_task(task));
            }
        }

        // Works.
        let mut works: Vec<WorkNode> = rows("work")
            .iter()
            .filter_map(|r| {
                let b = &r["body"];
                let id = s(b, "id");
                if id.is_empty() {
                    return None;
                }
                let kind = b["kind"].as_str().unwrap_or("task");
                let need = s(b, "original_need");
                let brief = handle(r);
                let mut work_members = members.remove(id).unwrap_or_default();
                work_members.sort_by(|a, b| {
                    persona_rank
                        .get(a.as_str())
                        .copied()
                        .unwrap_or(usize::MAX)
                        .cmp(&persona_rank.get(b.as_str()).copied().unwrap_or(usize::MAX))
                        .then_with(|| a.cmp(b))
                });
                let mut work_invited = invited_members.remove(id).unwrap_or_default();
                work_invited.sort_by(|a, b| {
                    persona_rank
                        .get(a.as_str())
                        .copied()
                        .unwrap_or(usize::MAX)
                        .cmp(&persona_rank.get(b.as_str()).copied().unwrap_or(usize::MAX))
                        .then_with(|| a.cmp(b))
                });
                let mut work_declined = declined_members.remove(id).unwrap_or_default();
                work_declined.sort_by(|a, b| {
                    persona_rank
                        .get(a.0.as_str())
                        .copied()
                        .unwrap_or(usize::MAX)
                        .cmp(
                            &persona_rank
                                .get(b.0.as_str())
                                .copied()
                                .unwrap_or(usize::MAX),
                        )
                        .then_with(|| a.0.cmp(&b.0))
                });
                let participants = work_members.len();
                let (social_exchange_count, latest_social_exchange) = self
                    .work_social
                    .get(id)
                    .map_or((0, None), |acc| {
                        let latest =
                            format_social_exchange(kind, acc, &self.people, &self.asset_names);
                        (acc.exchange_count, latest)
                    });
                let mut work_agreements: Vec<AgreementSummary> = agreements_by_work
                    .remove(id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(ag_brief, endorsed_personas, mut ag)| {
                        let mut endorsed_accepted_participants = 0usize;
                        for pid in endorsed_personas {
                            if work_members.iter().any(|m| m.as_str() == pid) {
                                endorsed_accepted_participants += 1;
                            }
                        }
                        ag.participants = participants;
                        ag.current_brief = ag_brief == Some(brief.as_str());
                        ag.status = ai_personas::neural::agreements::compute_status(
                            ag.endorsed,
                            ag.dissented,
                            ag.withdrew,
                            endorsed_accepted_participants,
                            participants,
                            ag.current_brief,
                        );
                        ag
                    })
                    .collect();
                work_agreements.sort_by(|lhs, rhs| {
                    rhs.is_active()
                        .cmp(&lhs.is_active())
                        .then_with(|| lhs.is_withdrawn().cmp(&rhs.is_withdrawn()))
                        .then_with(|| rhs.current_brief.cmp(&lhs.current_brief))
                        .then_with(|| rhs.dissented.cmp(&lhs.dissented))
                        .then_with(|| rhs.endorsed.cmp(&lhs.endorsed))
                        .then_with(|| lhs.title.cmp(&rhs.title))
                        .then_with(|| lhs.reference.cmp(&rhs.reference))
                });
                let (events, last_seq) = self
                    .work_events
                    .get(id)
                    .map_or((0, None), |acc| {
                        (acc.count(self.hydration.events_complete), acc.max_seq)
                    });
                let (work_outcomes, outcomes_complete, outcomes_active, outcomes_unowned) =
                    outcomes_by_work.remove(id).unwrap_or_default();
                let WorkDeliveryTally {
                    refs: work_deliveries,
                    verified: deliveries_verified,
                    issues: deliveries_issues,
                    accepted: deliveries_accepted,
                } = deliveries_by_work.remove(id).unwrap_or_default();
                let mut work_delegated_tasks = delegated_by_work.remove(id).unwrap_or_default();
                work_delegated_tasks.sort_by(|a, b| {
                    b.is_active
                        .cmp(&a.is_active)
                        .then_with(|| b.updated.cmp(&a.updated))
                        .then_with(|| a.task_id.cmp(&b.task_id))
                });
                Some(WorkNode {
                    id: id.to_owned(),
                    kind: kind.to_owned(),
                    title: short_title(need, kind),
                    need: need.to_owned(),
                    phase: s(b, "phase").to_owned(),
                    brief,
                    members: work_members,
                    invited_members: work_invited,
                    declined_members: work_declined,
                    social_exchange_count,
                    latest_social_exchange,
                    outcomes: work_outcomes,
                    deliveries: work_deliveries,
                    agreements: work_agreements,
                    delegated_tasks: work_delegated_tasks,
                    deliveries_verified,
                    deliveries_issues,
                    deliveries_accepted,
                    outcomes_complete,
                    outcomes_active,
                    outcomes_unowned,
                    open_requests: requests_by_work.get(id).copied().unwrap_or(0),
                    events,
                    last_seq,
                })
            })
            .collect();
        drop(outcomes_by_work);
        drop(deliveries_by_work);
        drop(agreements_by_work);
        works.sort_by_key(|w| (!w.is_open(), std::cmp::Reverse(w.last_seq)));
        let mut work_idx: BTreeMap<String, usize> = BTreeMap::new();
        let mut work_last_seq: BTreeMap<String, Option<i64>> = BTreeMap::new();
        let mut open_works_by_persona: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (i, w) in works.iter().enumerate() {
            work_idx.entry(w.id.clone()).or_insert(i);
            work_last_seq.entry(w.id.clone()).or_insert(w.last_seq);
            if w.is_open() {
                for m in &w.members {
                    let list = open_works_by_persona.entry(m.clone()).or_default();
                    if list.last() != Some(&w.id) {
                        list.push(w.id.clone());
                    }
                }
            }
        }

        // Hydrate Node::User -> Node::Persona talk edges for broadcast user messages
        // once work membership is known (initial snapshot ingests events before records).
        if !self.recent_broadcast_user_messages_by_work_acc.is_empty() {
            let mut pending_broadcast_talk: Vec<(String, String, i64, Option<String>)> = Vec::new();
            for w in &works {
                if let Some(seqs) = self.recent_broadcast_user_messages_by_work_acc.get(&w.id) {
                    for &seq in seqs {
                        let snippet = self
                            .timeline
                            .binary_search_by_seq(seq)
                            .ok()
                            .map(|i| self.timeline[i].summary.clone());
                        for m in &w.members {
                            if self.broadcast_user_talk_applied.insert((seq, m.clone())) {
                                pending_broadcast_talk.push((
                                    w.id.clone(),
                                    m.clone(),
                                    seq,
                                    snippet.clone(),
                                ));
                            }
                        }
                    }
                }
            }
            for (work_id, member, seq, snippet) in pending_broadcast_talk {
                self.record_peer_talk(
                    &work_id,
                    Node::User,
                    Node::Persona(member),
                    seq,
                    snippet.as_deref(),
                );
            }
            self.prune_broadcast_user_talk_applied();
        }

        // Edges & bidirectional persona peer links.
        let mut edges = Vec::new();
        for w in &works {
            for m in &w.members {
                edges.push(Edge {
                    from: Node::Persona(m.clone()),
                    to: Node::Work(w.id.clone()),
                });
            }
            for m in &w.invited_members {
                if !w.members.contains(m) {
                    edges.push(Edge {
                        from: Node::Persona(m.clone()),
                        to: Node::Work(w.id.clone()),
                    });
                }
            }
        }
        for (from, to) in self.talk.keys() {
            edges.push(Edge {
                from: from.clone(),
                to: to.clone(),
            });
        }
        for h in rows("handoffs") {
            let b = if h["body"].is_object() { &h["body"] } else { h };
            let (from, to) = (s(b, "from"), s(b, "to"));
            if !from.is_empty() && !to.is_empty() {
                edges.push(Edge {
                    from: Node::Persona(from.to_owned()),
                    to: Node::Persona(to.to_owned()),
                });
            }
        }
        for d in &deliveries {
            if !d.owner.is_empty() {
                edges.push(Edge {
                    from: Node::Persona(d.owner.clone()),
                    to: Node::Delivery(d.reference.clone()),
                });
            }
            edges.push(Edge {
                from: Node::Work(d.work.clone()),
                to: Node::Delivery(d.reference.clone()),
            });
        }
        self.unreviewed_partial_count = needs
            .iter()
            .filter(|n| n.kind == NeedKind::Review && !n.urgent)
            .count();
        self.paused_count = needs.iter().filter(|n| n.kind == NeedKind::Paused).count();
        self.workspace_hold_active = self
            .controls
            .iter()
            .any(|c| matches!(s(c, "scope"), "global" | "admission"));
        self.open_works = works
            .iter()
            .filter(|w| w.is_open())
            .map(|w| w.id.clone())
            .collect();
        self.works = SharedVec::from_vec(works);
        self.outcomes = SharedVec::from_vec(outcomes);
        self.deliveries = SharedVec::from_vec(deliveries);
        self.edges = SharedVec::from_vec(edges);
        self.needs = SharedVec::from_vec(needs);
        self.work_idx = Arc::new(work_idx);
        self.outcome_idx = Arc::new(outcome_idx);
        self.delivery_idx = Arc::new(delivery_idx);
        self.need_idx = Arc::new(need_idx);
        self.outcomes_by_owner = outcomes_by_owner;
        self.deliveries_by_owner = deliveries_by_owner;
        self.rebuild_peers();
        self.work_last_seq = work_last_seq;
        self.open_works_by_persona = open_works_by_persona;
        self.rebuild_persona_base_and_participants();
        if !self.recent_broadcast_user_messages_by_work_acc.is_empty() {
            self.rebuild_recent_by_persona();
        }
        if !self.recent_by_outcome_id_acc.is_empty() || !self.recent_by_outcome_ref_acc.is_empty() {
            self.rebuild_recent_by_outcome();
        }
    }

    fn compute_persona_base_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.people.len().hash(&mut h);
        for row in &self.people {
            row.id.hash(&mut h);
            match self.baselines.get(&row.id) {
                None => 0u8.hash(&mut h),
                Some(ev) => {
                    1u8.hash(&mut h);
                    ev.model.hash(&mut h);
                    ev.contract.hash(&mut h);
                    ev.outputs.len().hash(&mut h);
                    for (axis_id, output) in &ev.outputs {
                        axis_id.hash(&mut h);
                        output.value.to_bits().hash(&mut h);
                    }
                }
            }
        }
        h.finish()
    }

    fn rebuild_persona_base_and_participants(&mut self) {
        if self.people.is_empty() {
            self.persona_base_cache.clear();
            self.persona_base_fingerprint = 0;
        } else {
            let fp = self.compute_persona_base_fingerprint();
            if fp != self.persona_base_fingerprint || self.persona_base_cache.is_empty() {
                let cohort_colors =
                    theme::cohort_persona_colors(self.people.iter().map(|row| row.id.as_str()));
                self.persona_base_cache = self
                    .people
                    .iter()
                    .map(|row| {
                        let baseline = self.baselines.get(&row.id);
                        let radar_base = baseline.map(radar_points).unwrap_or_default();
                        let sigil_base = baseline.and_then(|ev| eval_sigil_axes(ev, &radar_base));
                        let color = cohort_colors
                            .get(&row.id)
                            .copied()
                            .unwrap_or_else(|| theme::persona_color(&row.id));
                        (
                            row.id.clone(),
                            PersonaBaseCache {
                                radar_base,
                                sigil_base,
                                color,
                            },
                        )
                    })
                    .collect();
                self.persona_base_fingerprint = fp;
            }
        }

        let mut work_participants: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for w in &self.works {
            let entry = work_participants.entry(w.id.clone()).or_default();
            for m in &w.members {
                entry.insert(m.clone());
            }
            for m in &w.invited_members {
                entry.insert(m.clone());
            }
            for (m, _) in &w.declined_members {
                entry.insert(m.clone());
            }
        }
        for (pid, parts) in &self.parts_by_persona {
            for p in parts {
                let wid = s(p, "work");
                if !wid.is_empty() && self.work_idx.contains_key(wid) {
                    work_participants
                        .entry(wid.to_owned())
                        .or_default()
                        .insert(pid.clone());
                }
            }
        }
        for d in &self.deliveries {
            if !d.work.is_empty() && !d.owner.is_empty() && self.work_idx.contains_key(&d.work) {
                work_participants
                    .entry(d.work.clone())
                    .or_default()
                    .insert(d.owner.clone());
            }
        }
        for o in &self.outcomes {
            if !o.work.is_empty() && !o.owner.is_empty() && self.work_idx.contains_key(&o.work) {
                work_participants
                    .entry(o.work.clone())
                    .or_default()
                    .insert(o.owner.clone());
            }
        }
        for c in &self.active {
            let wid = s(c, "work");
            let actor = s(c, "actor");
            if !wid.is_empty() && !actor.is_empty() && self.work_idx.contains_key(wid) {
                work_participants
                    .entry(wid.to_owned())
                    .or_default()
                    .insert(actor.to_owned());
            }
        }
        for c in &self.uncertain_calls {
            let wid = s(c, "work");
            let actor = s(c, "actor");
            if !wid.is_empty() && !actor.is_empty() && self.work_idx.contains_key(wid) {
                work_participants
                    .entry(wid.to_owned())
                    .or_default()
                    .insert(actor.to_owned());
            }
        }
        for e in &self.effects {
            let wid = s(e, "work");
            let actor = s(e, "actor");
            if !wid.is_empty() && !actor.is_empty() && self.work_idx.contains_key(wid) {
                work_participants
                    .entry(wid.to_owned())
                    .or_default()
                    .insert(actor.to_owned());
            }
        }
        for task in &self.delegated_tasks {
            if !task.work.is_empty()
                && !task.actor.is_empty()
                && self.work_idx.contains_key(task.work.as_str())
            {
                work_participants
                    .entry(task.work.clone())
                    .or_default()
                    .insert(task.actor.clone());
            }
        }
        self.work_participants_base = work_participants;
    }

    fn compute_dirty_personas<'a>(
        &'a self,
        prev: &'a StageModel,
        runner: &'a RunnerObservation,
        streams: &'a BTreeMap<String, Progress>,
        active_workcells: &'a [WorkcellSummary],
        now_unix: i64,
    ) -> Option<BTreeSet<&'a str>> {
        let prev_runner = self.last_runner.as_ref()?;
        let runner_alive = matches!(runner, RunnerObservation::Observed { .. });
        if prev_runner.observed != runner_alive {
            return None;
        }
        let mut dirty: BTreeSet<&'a str> = BTreeSet::new();
        for pid in prev_runner.workers.keys() {
            dirty.insert(pid.as_str());
        }
        if let RunnerObservation::Observed { workers, .. } = runner {
            for pid in workers.keys() {
                dirty.insert(pid.as_str());
            }
        }
        for wc in &prev.active_workcells {
            if !wc.actor.is_empty() {
                dirty.insert(wc.actor.as_str());
            }
        }
        for wc in active_workcells {
            if !wc.actor.is_empty() {
                dirty.insert(wc.actor.as_str());
            }
        }
        for pid in self.recovery.keys() {
            dirty.insert(pid.as_str());
        }
        if !runner_alive {
            for p in &prev.personas {
                if p.live || p.state.is_live() {
                    dirty.insert(p.id.as_str());
                }
            }
        }

        let mut changed_stream_keys: Vec<&'a str> = Vec::new();
        let mut prev_idx = 0usize;
        let prev_streams = &self.last_streams;
        for (lk, lv) in streams {
            while prev_idx < prev_streams.len() && prev_streams[prev_idx].id.as_str() < lk.as_str()
            {
                changed_stream_keys.push(prev_streams[prev_idx].id.as_str());
                prev_idx += 1;
            }
            if prev_idx < prev_streams.len() && prev_streams[prev_idx].id.as_str() == lk.as_str() {
                if !stream_entry_matches(&prev_streams[prev_idx], lv, now_unix) {
                    changed_stream_keys.push(lk.as_str());
                }
                prev_idx += 1;
            } else {
                changed_stream_keys.push(lk.as_str());
            }
        }
        while prev_idx < prev_streams.len() {
            changed_stream_keys.push(prev_streams[prev_idx].id.as_str());
            prev_idx += 1;
        }

        if !changed_stream_keys.is_empty() {
            let mut non_workcell_keys: BTreeSet<&'a str> = BTreeSet::new();
            for key in changed_stream_keys {
                if let Some(rest) = key.strip_prefix("workcell:") {
                    if let Some((_, actor)) = rest.rsplit_once(':') {
                        if !actor.is_empty() {
                            dirty.insert(actor);
                        }
                    }
                } else {
                    non_workcell_keys.insert(key);
                }
            }
            if !non_workcell_keys.is_empty() {
                for c in &self.active {
                    let cid = s(c, "id");
                    if !cid.is_empty() && non_workcell_keys.contains(cid) {
                        let actor = s(c, "actor");
                        if !actor.is_empty() {
                            dirty.insert(actor);
                        }
                    }
                }
                for e in &self.effects {
                    let eid = s(e, "id");
                    let job = e["job"].as_str().unwrap_or("");
                    if (!eid.is_empty() && non_workcell_keys.contains(eid))
                        || (!job.is_empty() && non_workcell_keys.contains(job))
                    {
                        let actor = s(e, "actor");
                        if !actor.is_empty() {
                            dirty.insert(actor);
                        }
                    }
                }
            }
        }

        Some(dirty)
    }

    fn personas_all(
        &self,
        runner: &RunnerObservation,
        streams: &BTreeMap<String, Progress>,
        active_workcells: &[WorkcellSummary],
        prev_model: Option<&StageModel>,
        now_unix: i64,
    ) -> PersonasBuildResult {
        let dirty_personas = prev_model.and_then(|prev| {
            self.compute_dirty_personas(prev, runner, streams, active_workcells, now_unix)
        });
        let personas_vec: Vec<Arc<PersonaNow>> = self
            .people
            .iter()
            .filter_map(|row| {
                if let (Some(prev), Some(dirty)) = (prev_model, dirty_personas.as_ref()) {
                    if !dirty.contains(row.id.as_str()) {
                        if let Some(cached) = prev
                            .persona_idx
                            .get(row.id.as_str())
                            .and_then(|&idx| prev.personas.get_arc(idx))
                        {
                            return Some(Arc::clone(cached));
                        }
                    }
                }
                let base = self.persona_base_cache.get(row.id.as_str())?;
                Some(Arc::new(self.build_persona_now(
                    row,
                    base,
                    None,
                    runner,
                    streams,
                    active_workcells,
                    now_unix,
                )))
            })
            .collect();
        let personas = SharedPersonas::from_arcs(personas_vec);

        let mut dynamic_extra: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut live_work_ids: BTreeSet<&str> = BTreeSet::new();
        if let RunnerObservation::Observed { workers, .. } = runner {
            for (actor, wid) in workers {
                if !wid.is_empty()
                    && !actor.is_empty()
                    && self.work_idx.contains_key(wid.as_str())
                {
                    live_work_ids.insert(wid.as_str());
                    let already_in_base = self
                        .work_participants_base
                        .get(wid.as_str())
                        .is_some_and(|set| set.contains(actor.as_str()));
                    if !already_in_base {
                        dynamic_extra
                            .entry(wid.as_str())
                            .or_default()
                            .insert(actor.as_str());
                    }
                }
            }
        }
        for wc in active_workcells {
            if !wc.work.is_empty()
                && !wc.actor.is_empty()
                && self.work_idx.contains_key(wc.work.as_str())
            {
                live_work_ids.insert(wc.work.as_str());
                let already_in_base = self
                    .work_participants_base
                    .get(wc.work.as_str())
                    .is_some_and(|set| set.contains(wc.actor.as_str()));
                if !already_in_base {
                    dynamic_extra
                        .entry(wc.work.as_str())
                        .or_default()
                        .insert(wc.actor.as_str());
                }
            }
        }
        for key in streams.keys() {
            if let Some(rest) = key.strip_prefix("workcell:") {
                if let Some((wid, _)) = rest.rsplit_once(':') {
                    if !wid.is_empty() && self.work_idx.contains_key(wid) {
                        live_work_ids.insert(wid);
                    }
                }
            }
        }

        let mut personas_by_work: BTreeMap<String, SharedPersonas> = BTreeMap::new();
        let mut persona_work_idx: PersonaWorkIndex = BTreeMap::new();
        for (wid, base_participants) in &self.work_participants_base {
            let extra = dynamic_extra.get(wid.as_str());
            if let Some(prev) = prev_model {
                if let (Some(cached_list), Some(cached_idx)) = (
                    prev.personas_by_work.get(wid.as_str()),
                    prev.persona_work_idx.get(wid.as_str()),
                ) {
                    let can_reuse_clean_work = dirty_personas.as_ref().is_some_and(|dirty| {
                        extra.is_none()
                            && !base_participants
                                .iter()
                                .any(|pid| dirty.contains(pid.as_str()))
                            && !cached_list.iter().any(|p| dirty.contains(p.id.as_str()))
                    });
                    let can_reuse_quiet_closed = extra.is_none()
                        && !self.open_works.contains(wid.as_str())
                        && !live_work_ids.contains(wid.as_str())
                        && !cached_list.iter().any(|p| p.live || p.state.is_live());
                    if can_reuse_clean_work || can_reuse_quiet_closed {
                        personas_by_work.insert(wid.clone(), cached_list.clone());
                        persona_work_idx.insert(wid.clone(), Arc::clone(cached_idx));
                        continue;
                    }
                }
            }
            let cap = base_participants.len() + extra.map_or(0, BTreeSet::len);
            let mut list: Vec<Arc<PersonaNow>> = Vec::with_capacity(cap);
            let mut idx_map: BTreeMap<String, usize> = BTreeMap::new();
            let prev_work_cached = prev_model.and_then(|prev| {
                Some((
                    prev.personas_by_work.get(wid.as_str())?,
                    prev.persona_work_idx.get(wid.as_str())?,
                ))
            });
            for row in &self.people {
                let in_work = base_participants.contains(row.id.as_str())
                    || extra.is_some_and(|set| set.contains(row.id.as_str()));
                if !in_work {
                    continue;
                }
                let cached_persona = if let (Some((prev_list, prev_idx)), Some(dirty)) =
                    (prev_work_cached, dirty_personas.as_ref())
                {
                    if !dirty.contains(row.id.as_str()) {
                        prev_idx
                            .get(row.id.as_str())
                            .and_then(|&i| prev_list.get_arc(i))
                            .map(Arc::clone)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let persona_now = match cached_persona {
                    Some(cached) => cached,
                    None => {
                        let Some(base) = self.persona_base_cache.get(row.id.as_str()) else {
                            continue;
                        };
                        Arc::new(self.build_persona_now(
                            row,
                            base,
                            Some(wid.as_str()),
                            runner,
                            streams,
                            active_workcells,
                            now_unix,
                        ))
                    }
                };
                let idx = list.len();
                list.push(persona_now);
                idx_map.insert(row.id.clone(), idx);
            }
            if !list.is_empty() {
                personas_by_work.insert(wid.clone(), SharedPersonas::from_arcs(list));
                persona_work_idx.insert(wid.clone(), Arc::new(idx_map));
            }
        }
        for (wid, extra) in dynamic_extra {
            if self.work_participants_base.contains_key(wid) {
                continue;
            }
            let mut list: Vec<Arc<PersonaNow>> = Vec::with_capacity(extra.len());
            let mut idx_map: BTreeMap<String, usize> = BTreeMap::new();
            for row in &self.people {
                if !extra.contains(row.id.as_str()) {
                    continue;
                }
                let Some(base) = self.persona_base_cache.get(row.id.as_str()) else {
                    continue;
                };
                let idx = list.len();
                list.push(Arc::new(self.build_persona_now(
                    row,
                    base,
                    Some(wid),
                    runner,
                    streams,
                    active_workcells,
                    now_unix,
                )));
                idx_map.insert(row.id.clone(), idx);
            }
            if !list.is_empty() {
                personas_by_work.insert(wid.to_owned(), SharedPersonas::from_arcs(list));
                persona_work_idx.insert(wid.to_owned(), Arc::new(idx_map));
            }
        }

        (personas, personas_by_work, persona_work_idx)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_persona_now(
        &self,
        row: &PersonRow,
        base: &PersonaBaseCache,
        scope_work: Option<&str>,
        runner: &RunnerObservation,
        streams: &BTreeMap<String, Progress>,
        active_workcells: &[WorkcellSummary],
        now_unix: i64,
    ) -> PersonaNow {
        let PersonRow {
            id,
            label,
            epoch,
            model,
            provider_route,
            retired,
            seed,
        } = row;
        let workers = match runner {
            RunnerObservation::Observed { workers, .. } => Some(workers),
            _ => None,
        };
        let runner_alive = workers.is_some();
        let has_worker =
            |work: &str, id: &str| workers.is_some_and(|w| w.get(id).is_some_and(|x| x == work));
        let work_matches = |w: &str| scope_work.is_none_or(|sw| w == sw);
        let held_control = |id: &str, work: &str| -> Option<&Value> {
            let mut best: Option<(u8, &Value)> = None;
            for c in &self.controls {
                let scope = s(c, "scope");
                let rank = if scope.strip_prefix("persona:") == Some(id) {
                    0
                } else if !work.is_empty() && scope.strip_prefix("work:") == Some(work) {
                    1
                } else if scope == "global" {
                    2
                } else if scope == "admission" {
                    3
                } else {
                    continue;
                };
                if best.is_none_or(|(best_rank, _)| rank < best_rank) {
                    best = Some((rank, c));
                }
            }
            best.map(|(_, c)| c)
        };
        let mine: &[Value] = self
            .parts_by_persona
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let works: &[String] = self
            .open_works_by_persona
            .get(id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let call = self.active.iter().find(|c| {
            let cw = s(c, "work");
            c["actor"] == id.as_str()
                && work_matches(cw)
                && has_worker(cw, id)
                && matches!(
                    s(c, "state"),
                    "dispatched" | "probe_dispatched" | "prepared" | "probe_prepared" | "responded"
                )
        });
        let uncertain_call = self
            .uncertain_calls
            .iter()
            .find(|c| c["actor"] == id.as_str() && work_matches(s(c, "work")));
        let effect_has_fresh_stream = |e: &Value, ew: &str| -> bool {
            let eid = s(e, "id");
            if !eid.is_empty() && streams.get(eid).is_some_and(|p| stream_is_fresh(p, now_unix)) {
                return true;
            }
            if let Some(job_id) = e["job"].as_str().filter(|j| !j.is_empty()) {
                if streams
                    .get(job_id)
                    .is_some_and(|p| stream_is_fresh(p, now_unix))
                {
                    return true;
                }
            }
            let wc_key = format!("workcell:{ew}:{id}");
            streams
                .get(&wc_key)
                .is_some_and(|p| stream_is_fresh(p, now_unix))
        };
        let effect = self
            .effects
            .iter()
            .filter(|e| {
                let ew = s(e, "work");
                e["actor"] == id.as_str()
                    && work_matches(ew)
                    && matches!(s(e, "state"), "dispatched" | "pending" | "uncertain")
                    && (s(e, "state") == "uncertain"
                        || has_worker(ew, id)
                        || runner_alive
                        || (e["job"].is_string()
                            && s(e, "state") == "dispatched"
                            && effect_has_fresh_stream(e, ew)))
            })
            .min_by_key(|e| {
                let on_worker = has_worker(s(e, "work"), id);
                let is_uncertain = s(e, "state") == "uncertain";
                let state_rank: u8 = match s(e, "state") {
                    "uncertain" => 0,
                    "dispatched" => 1,
                    "pending" => 2,
                    _ => 3,
                };
                let is_bg_job = e["job"].is_string();
                (!is_uncertain && !on_worker, state_rank, is_bg_job)
            });
        let worker_work = workers
            .and_then(|w| w.get(id))
            .filter(|w| work_matches(w.as_str()))
            .cloned();
        let any_active_workcell: Option<WorkcellSummary> = active_workcells
            .iter()
            .filter(|wc| wc.actor == *id && work_matches(&wc.work))
            .max_by(|a, b| a.updated.cmp(&b.updated).then_with(|| b.task_id.cmp(&a.task_id)))
            .cloned();
        let fallback_open_part = || {
            mine.iter()
                .filter(|p| {
                    let w = s(p, "work");
                    !w.is_empty() && self.open_works.contains(w)
                })
                .max_by_key(|p| {
                    let w = s(p, "work");
                    let active_rank: u8 = if p["accepted"] == true
                        && p["declined"] != true
                        && p["departure"].is_null()
                        && p["closed_by_activity"].is_null()
                    {
                        3
                    } else if p["accepted"] != true
                        && p["declined"] != true
                        && p["departure"].is_null()
                    {
                        2
                    } else if p["departure"].is_string() || p["departure"].is_object() {
                        1
                    } else {
                        0
                    };
                    let last_seq = self.work_last_seq.get(w).copied().flatten().unwrap_or(0);
                    let turn = p["turn"].as_u64().unwrap_or(0);
                    (active_rank, last_seq, turn)
                })
        };
        let (work, part) = if let Some(wid) = scope_work {
            let scoped_part = mine.iter().find(|p| s(p, "work") == wid);
            (Some(wid.to_owned()), scoped_part)
        } else {
            let primary_work = call
                .map(|c| s(c, "work"))
                .filter(|w| !w.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    effect
                        .map(|e| s(e, "work"))
                        .filter(|w| !w.is_empty())
                        .map(str::to_owned)
                })
                .or_else(|| {
                    uncertain_call
                        .map(|c| s(c, "work"))
                        .filter(|w| !w.is_empty())
                        .map(str::to_owned)
                })
                .or(worker_work.clone())
                .or_else(|| {
                    any_active_workcell
                        .as_ref()
                        .map(|wc| wc.work.clone())
                        .filter(|w| !w.is_empty())
                })
                .or_else(|| works.first().cloned())
                .or_else(|| fallback_open_part().map(|p| s(p, "work").to_owned()));
            let primary_part = primary_work
                .as_deref()
                .and_then(|w| mine.iter().find(|p| s(p, "work") == w));
            (primary_work, primary_part)
        };
        let part_inactive_for_next = part.is_some_and(|p| {
            p["declined"] == true
                || p["departure"].is_string()
                || p["departure"].is_object()
                || !p["closed_by_activity"].is_null()
                || !self.open_works.contains(s(p, "work"))
        });
        let remaining: Vec<String> = if part_inactive_for_next {
            Vec::new()
        } else {
            part.and_then(|p| p["last_judgment"]["remaining"].as_array())
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|t| !t.trim().is_empty() && !is_runtime_bookkeeping_text(t))
                .map(|t| humanize_next_step_text(t, &self.asset_names))
                .filter(|t| !t.is_empty())
                .collect()
        };
        let next_step = remaining.first().cloned();
        let sanitize_stance = |raw: &str| -> Option<String> {
            let auth = authentic_stance_text(raw, 240)?;
            let cleaned = sanitize_stage_text_with_assets(&auth, 240, Some(&self.asset_names));
            authentic_stance_text(&cleaned, 240)
        };
        let stance = part
            .and_then(|p| p["last_judgment"]["reason"].as_str())
            .and_then(&sanitize_stance)
            .or_else(|| {
                work.as_deref().and_then(|w| {
                    self.commitment_by_work
                        .get(&(w.to_owned(), id.clone()))
                        .and_then(|(_, commit)| sanitize_stance(commit))
                })
            })
            .or_else(|| {
                part.and_then(|p| p["appraisal_use"]["reason"].as_str())
                    .and_then(&sanitize_stance)
            })
            .or_else(|| {
                work.as_deref().and_then(|w| {
                    self.appraisal_reason_by_work
                        .get(&(w.to_owned(), id.clone()))
                        .and_then(|(_, reason)| sanitize_stance(reason))
                })
            })
            .or_else(|| {
                self.character_intent
                    .get(id)
                    .and_then(|intent| sanitize_stance(intent))
            })
            .or_else(|| {
                scope_work
                    .is_none()
                    .then(|| {
                        self.commitment_by_persona
                            .get(id)
                            .and_then(|(_, commit)| sanitize_stance(commit))
                            .or_else(|| {
                                self.appraisal_reason
                                    .get(id)
                                    .and_then(|(_, reason)| sanitize_stance(reason))
                            })
                    })
                    .flatten()
            })
            .or_else(|| seed_stance_excerpt(seed).and_then(|ex| sanitize_stance(&ex)));
        let effective_work = scope_work.or(work.as_deref());
        let (last_created, last_line) = match effective_work {
            Some(wid) => self
                .authored_by_work
                .get(&(wid.to_owned(), id.clone()))
                .map_or((None, None), |acc| {
                    (
                        acc.max_created,
                        acc.latest_summary
                            .as_deref()
                            .map(|l| sanitize_stage_text_with_assets(l, 200, Some(&self.asset_names)))
                            .filter(|l| !l.is_empty()),
                    )
                }),
            None => self
                .authored
                .get(id)
                .map_or((None, None), |acc| {
                    (
                        acc.max_created,
                        acc.latest_summary
                            .as_deref()
                            .map(|l| sanitize_stage_text_with_assets(l, 200, Some(&self.asset_names)))
                            .filter(|l| !l.is_empty()),
                    )
                }),
        };
        let turn = if scope_work.is_some() {
            part.and_then(|p| p["turn"].as_u64()).unwrap_or(0)
        } else {
            part.and_then(|p| p["turn"].as_u64())
                .or_else(|| mine.iter().filter_map(|p| p["turn"].as_u64()).max())
                .unwrap_or(0)
        };
        let active_call_model: Option<String> = call
            .or(uncertain_call)
            .and_then(|c| {
                c["prepared_selection"]["model"]
                    .as_str()
                    .or_else(|| c["model"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                (call.is_some() || uncertain_call.is_some() || worker_work.is_some())
                    .then(|| model.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        // Populate `active_workcell` whenever this persona has an active delegated task or
        // live `.stream-wc-*` progress, independent of whether a direct call or effect is active.
        let active_workcell: Option<WorkcellSummary> = effective_work
            .and_then(|wid| {
                active_workcells
                    .iter()
                    .filter(|wc| wc.actor == *id && wc.work == wid)
                    .max_by(|a, b| a.updated.cmp(&b.updated).then_with(|| b.task_id.cmp(&a.task_id)))
                    .cloned()
            })
            .or(any_active_workcell);
        let recent_workcell: Option<WorkcellSummary> = effective_work.and_then(|wid| {
            self.delegated_tasks
                .iter()
                .filter(|t| {
                    t.actor == *id
                        && t.work == wid
                        && matches!(t.status.as_str(), "completed" | "failed")
                })
                .max_by(|a, b| a.updated.cmp(&b.updated).then_with(|| b.task_id.cmp(&a.task_id)))
                .map(workcell_summary_from_task)
        });
        let workcell_progress = (call.is_none() && effect.is_none())
            .then(|| {
                if let Some(ref wc) = active_workcell {
                    streams.get(&format!("workcell:{}:{}", wc.work, wc.actor))
                } else if let Some(sw) = scope_work {
                    streams.get(&format!("workcell:{sw}:{id}"))
                } else {
                    let suffix = format!(":{id}");
                    streams
                        .iter()
                        .filter(|(k, p)| {
                            k.starts_with("workcell:")
                                && k.ends_with(&suffix)
                                && (runner_alive || stream_is_fresh(p, now_unix))
                                && k.strip_prefix("workcell:")
                                    .and_then(|rest| rest.strip_suffix(&suffix))
                                    .is_some_and(&work_matches)
                        })
                        .max_by_key(|(_, p)| p.observed_at)
                        .map(|(_, p)| p)
                }
            })
            .flatten()
            .filter(|wp| runner_alive || stream_is_fresh(wp, now_unix));
        let workcell_meta: Option<(String, String, Option<i64>)> = workcell_progress
            .and_then(|wp| wp.invocation_tag())
            .and_then(parse_workcell_tag);
        let call_id = call
            .map(|c| s(c, "id"))
            .or_else(|| effect.map(|e| s(e, "id")))
            .or_else(|| uncertain_call.map(|c| s(c, "id")))
            .filter(|cid| !cid.is_empty())
            .map(str::to_owned)
            .or_else(|| active_workcell.as_ref().map(|wc| wc.task_id.clone()))
            .or_else(|| workcell_meta.as_ref().map(|(tid, _, _)| tid.clone()));
        let call_stage = if let Some(c) = call {
            let stage = s(c, "stage");
            if s(c, "state").starts_with("probe_") || stage == "assessment" {
                "probe".to_owned()
            } else {
                match stage {
                    "ordinary" => "ordinary".to_owned(),
                    other if !other.is_empty() && other != "unknown" => other.to_owned(),
                    _ => "ordinary".to_owned(),
                }
            }
        } else if effect.is_some() {
            "tool".to_owned()
        } else if active_workcell.is_some() || workcell_progress.is_some() {
            "workcell".to_owned()
        } else if uncertain_call.is_some() {
            "uncertain".to_owned()
        } else if worker_work.is_some() {
            "preparing".to_owned()
        } else {
            String::new()
        };
        let progress = call
            .and_then(|c| streams.get(s(c, "id")))
            .or(workcell_progress);
        let stream_bytes = progress.map_or(0, |p| p.stream_bytes);
        let stream_observed_at = progress.map(|p| p.observed_at).filter(|&ts| ts > 0);
        let call_started_at = if let Some(c) = call {
            c["created"]
                .as_i64()
                .filter(|&ts| ts > 0)
                .or_else(|| c["updated"].as_i64().filter(|&ts| ts > 0))
        } else if let Some(e) = effect {
            e["started"]
                .as_i64()
                .filter(|&ts| ts > 0)
                .or_else(|| {
                    e["foreground"]["accepted_at"]
                        .as_i64()
                        .filter(|&ts| ts > 0)
                })
                .or_else(|| e["accepted_at"].as_i64().filter(|&ts| ts > 0))
                .or_else(|| e["created"].as_i64().filter(|&ts| ts > 0))
                .or_else(|| e["updated"].as_i64().filter(|&ts| ts > 0))
        } else if active_workcell.is_some() || workcell_progress.is_some() {
            workcell_meta
                .as_ref()
                .and_then(|(_, _, created)| *created)
                .filter(|&ts| ts > 0)
                .or_else(|| {
                    active_workcell.as_ref().and_then(|wc| {
                        self.delegated_tasks
                            .iter()
                            .find(|t| t.task_id == wc.task_id)
                            .map(|t| t.created)
                            .filter(|&ts| ts > 0)
                    })
                })
                .or_else(|| workcell_progress.map(|wp| wp.observed_at).filter(|&ts| ts > 0))
                .or_else(|| active_workcell.as_ref().map(|wc| wc.updated).filter(|&ts| ts > 0))
        } else {
            None
        };
        let mut waiting_on = None;
        let mut pause_reason = None;
        let mut paused_at = None;
        let mut draft = None;
        let mut live_draft = None;
        let mut live_reasoning = None;
        let mut live_reply = None;
        let mut live_peer_text = None;
        let mut live_peer_target = None;
        let mut live_kind = None;
        let mut draft_truncated = false;
        let mut tool = None;
        let mut tool_target = None;
        let mut tool_queued = false;
        let mut active_phase_detail = None;
        let (state, doing) = if let Some(c) = call {
            let mut has_reply_draft = false;
            if let Some(reply) = progress.and_then(|p| p.reply_draft.as_ref()) {
                let (_, _, cleaned) =
                    clean_live_voice_channel(&reply.text, id, label, &self.asset_names);
                if let Some(clean) = cleaned {
                    has_reply_draft = true;
                    live_reply = Some(clean.clone());
                    live_draft = Some(clean.clone());
                    draft_truncated = reply.truncated;
                    let snippet = tail(&clean, 220);
                    if !snippet.is_empty() {
                        draft = Some(snippet);
                    }
                }
            }
            if let Some(p) = progress {
                live_kind = p.live_kind;
                live_peer_target = p
                    .live_peer_target
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned);
                if let Some(raw_reasoning) = p.live_reasoning.as_deref() {
                    let (inf_kind, inf_target, cleaned) =
                        clean_live_voice_channel(raw_reasoning, id, label, &self.asset_names);
                    if live_kind.is_none() {
                        live_kind = inf_kind;
                    }
                    if live_peer_target.is_none() {
                        live_peer_target = inf_target;
                    }
                    live_reasoning = cleaned;
                }
                if let Some(raw_peer) = p.live_peer_text.as_deref() {
                    let (inf_kind, inf_target, cleaned) =
                        clean_live_voice_channel(raw_peer, id, label, &self.asset_names);
                    if live_peer_target.is_none() {
                        live_peer_target = inf_target;
                    }
                    let peer_is_respond = live_peer_target.is_none()
                        && cleaned.as_deref().is_some_and(|t| {
                            t.starts_with("Accepting") || t.starts_with("Declining")
                        });
                    if live_kind.is_none() {
                        live_kind = if has_reply_draft || peer_is_respond {
                            inf_kind.filter(|&k| k != LivePreviewKind::PeerMessage)
                        } else {
                            inf_kind.or(Some(LivePreviewKind::PeerMessage))
                        };
                    }
                    live_peer_text = cleaned;
                }
            }
            if let Some(preview) = progress.and_then(|p| p.live_preview.as_deref()) {
                let (inf_kind, inf_target, cleaned) =
                    clean_live_voice_channel(preview, id, label, &self.asset_names);
                if live_peer_target.is_none() {
                    live_peer_target = inf_target;
                }
                if live_kind.is_none() {
                    let preview_is_respond = live_peer_target.is_none()
                        && cleaned.as_deref().is_some_and(|t| {
                            t.starts_with("Accepting") || t.starts_with("Declining")
                        });
                    live_kind = if has_reply_draft || preview_is_respond {
                        inf_kind.filter(|&k| k != LivePreviewKind::PeerMessage)
                    } else {
                        inf_kind
                    };
                }
                if let Some(clean) = cleaned {
                    let preview_is_peer = inf_kind == Some(LivePreviewKind::PeerMessage)
                        || live_kind == Some(LivePreviewKind::PeerMessage)
                        || (live_peer_target.is_some()
                            && preview.trim_start().starts_with("To "))
                        || (live_peer_target.is_some()
                            && preview.trim_start().starts_with("Inviting "));
                    if preview_is_peer {
                        if live_peer_text.is_none() {
                            live_peer_text = Some(clean);
                        }
                    } else if live_reasoning.is_none() && live_peer_text.is_none() {
                        live_reasoning = Some(clean);
                    }
                }
            }
            if live_draft.is_none() {
                let rich_fallback = match live_kind {
                    Some(LivePreviewKind::PeerMessage) => live_peer_text.as_deref(),
                    Some(LivePreviewKind::Thinking) => live_reasoning.as_deref(),
                    _ => live_peer_text.as_deref().or(live_reasoning.as_deref()),
                };
                if let Some(clean) = rich_fallback {
                    if !clean.trim().is_empty() {
                        live_draft = Some(clean.to_owned());
                        let snippet = tail(clean, 220);
                        if !snippet.is_empty() {
                            draft = Some(snippet);
                        }
                    }
                }
            }
            let stage = s(c, "stage");
            let is_weighing_invite = part.is_some_and(|p| p["accepted"] != true);
            let is_peer_respond = live_peer_target.is_none()
                && live_peer_text
                    .as_deref()
                    .is_some_and(|t| t.starts_with("Accepting") || t.starts_with("Declining"));
            if is_peer_respond && live_kind == Some(LivePreviewKind::PeerMessage) {
                live_kind = Some(LivePreviewKind::Decision);
            }
            active_phase_detail = Some(if stage == "initialization" {
                "Awakening".to_owned()
            } else if is_weighing_invite || is_peer_respond {
                "Considering invitation".to_owned()
            } else if has_reply_draft {
                "Composing".to_owned()
            } else if live_peer_target.is_some()
                || live_peer_text.is_some()
                || live_kind == Some(LivePreviewKind::PeerMessage)
            {
                "To Peer".to_owned()
            } else if call_stage == "probe" {
                "Assessing".to_owned()
            } else {
                "Thinking".to_owned()
            });
            let doing = draft.clone().unwrap_or_else(|| match stage {
                "initialization" => "Birth Sanctum · Forging initial character compass".into(),
                "assessment" => "Assessing a decision".into(),
                "context_recovery" => "Recovering context".into(),
                _ if is_weighing_invite || is_peer_respond => "Considering invitation…".into(),
                _ if live_peer_target.is_some()
                    || live_peer_text.is_some()
                    || live_kind == Some(LivePreviewKind::PeerMessage) =>
                {
                    match live_peer_target.as_deref() {
                        Some(tgt) => {
                            let lbl = self
                                .people
                                .iter()
                                .find(|p| p.id == tgt)
                                .map_or(tgt, |p| p.label.as_str());
                            format!("Messaging {lbl}…")
                        }
                        None => "Responding to peer…".into(),
                    }
                }
                _ if stream_bytes > 0 => "Composing a decision…".into(),
                _ => "Deciding what to do".into(),
            });
            (NowState::Thinking, doing)
        } else if let Some(e) = effect {
            let raw_tool = s(e, "tool").trim();
            let eff_state = s(e, "state");
            let is_queued = eff_state == "pending";
            let is_uncertain = eff_state == "uncertain";
            tool_queued = is_queued;
            let target_str = e["target"]
                .as_str()
                .map(|t| truncate_inline(t, 240))
                .filter(|t| !t.is_empty())
                .or_else(|| {
                    e["foreground"]["program"]
                        .as_str()
                        .map(|t| truncate_inline(t, 240))
                        .filter(|t| !t.is_empty())
                });
            let short_target = target_str.as_deref().map(short_tool_target);
            tool_target = target_str;
            if raw_tool == "persona.initialize" {
                tool = Some("persona.initialize".to_owned());
                let doing = if is_queued {
                    "Queued · Forging initial compass".to_owned()
                } else if is_uncertain {
                    "Verifying initial character compass".to_owned()
                } else {
                    "Forging initial character compass".to_owned()
                };
                active_phase_detail = Some("Birth Sanctum · Forging compass".to_owned());
                (
                    if is_uncertain {
                        NowState::Uncertain
                    } else {
                        NowState::Acting
                    },
                    doing,
                )
            } else {
                let name = match short_target.as_deref() {
                    Some(tgt) if !raw_tool.is_empty() => {
                        if raw_tool == tgt
                            || raw_tool
                                .strip_suffix(tgt)
                                .is_some_and(|prefix| prefix.ends_with(" · "))
                        {
                            raw_tool.to_owned()
                        } else {
                            format!("{raw_tool} · {tgt}")
                        }
                    }
                    Some(tgt) => tgt.to_owned(),
                    None => raw_tool.to_owned(),
                };
                // Store pure tool name in `tool` (targets live in `tool_target`; `name` is used
                // in `doing` and `active_phase_detail`), preventing downstream double-concatenation.
                tool = (!raw_tool.is_empty()).then(|| raw_tool.to_owned());
                let doing = if is_queued {
                    if name.is_empty() {
                        "Queued tool".to_owned()
                    } else {
                        format!("Queued {name}")
                    }
                } else if is_uncertain {
                    if name.is_empty() {
                        "Verifying tool status".to_owned()
                    } else {
                        format!("Verifying {name}")
                    }
                } else if name.is_empty() {
                    "Running tool".to_owned()
                } else {
                    format!("Running {name}")
                };
                active_phase_detail = Some(if is_queued {
                    if name.is_empty() {
                        "Queued tool".to_owned()
                    } else {
                        format!("Queued tool · {name}")
                    }
                } else if is_uncertain {
                    if name.is_empty() {
                        "Checking tool outcome".to_owned()
                    } else {
                        format!("Checking {name}")
                    }
                } else if e["job"].is_string() {
                    if name.is_empty() {
                        "Background job running".to_owned()
                    } else if name.to_ascii_lowercase().contains("background") {
                        format!("Running {name}")
                    } else {
                        format!("Background · {name}")
                    }
                } else if name.is_empty() {
                    "Running tool".to_owned()
                } else {
                    format!("Running {name}")
                });
                (
                    if is_uncertain {
                        NowState::Uncertain
                    } else {
                        NowState::Acting
                    },
                    doing,
                )
            }
        } else if active_workcell.is_some() || workcell_progress.is_some() {
            let badge = if let Some(ref wc) = active_workcell {
                wc.badge_label()
            } else {
                let surface_raw = workcell_meta
                    .as_ref()
                    .map(|(_, s, _)| s.as_str())
                    .unwrap_or("workcell");
                let exec_surf = workcell_progress
                    .and_then(|wp| wp.workcell_execution_surface.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let exec_transport = workcell_progress
                    .and_then(|wp| wp.workcell_execution_transport.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let surface_label =
                    compute_workcell_surface_label(surface_raw, exec_surf, exec_transport);
                let model_raw = workcell_progress.and_then(|wp| {
                    wp.workcell_model_name
                        .as_deref()
                        .or(wp.workcell_model.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
                match model_raw {
                    Some(m) => format!(
                        "{surface_label} · {}",
                        crate::desktop::design::short_model_badge(m)
                    ),
                    None => surface_label,
                }
            };
            tool = Some("workcell.dispatch".to_owned());
            tool_target = Some(badge.clone());
            if let Some(wp) = workcell_progress {
                live_kind = wp.live_kind.or(Some(LivePreviewKind::Decision));
                if let Some(raw_r) = wp
                    .live_reasoning
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    live_reasoning = Some(raw_r.to_owned());
                }
                if let Some(raw_p) = wp
                    .live_preview
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    live_draft = Some(raw_p.to_owned());
                    let snippet = tail(raw_p, 220);
                    if !snippet.is_empty() {
                        draft = Some(snippet);
                    }
                } else if let Some(ref r) = live_reasoning {
                    live_draft = Some(r.clone());
                    let snippet = tail(r, 220);
                    if !snippet.is_empty() {
                        draft = Some(snippet);
                    }
                }
            } else {
                live_kind = Some(LivePreviewKind::Decision);
            }
            active_phase_detail = Some(badge.clone());
            let doing = draft.clone().unwrap_or_else(|| {
                if active_workcell
                    .as_ref()
                    .is_some_and(|wc| wc.status == "waiting_consultation")
                {
                    format!("Waiting consultation · {badge}")
                } else {
                    format!("Streaming via {badge}…")
                }
            });
            (NowState::Acting, doing)
        } else if let Some(uc) = uncertain_call {
            let stage = s(uc, "stage");
            let detail = match stage {
                "context_recovery" => "Uncertain context recovery call",
                "assessment" => "Uncertain assessment call",
                _ => "Uncertain model call",
            };
            active_phase_detail = Some(detail.to_owned());
            (
                NowState::Uncertain,
                format!("{detail} — outcome unverified"),
            )
        } else if worker_work.is_some() {
            let intent = part.and_then(|p| {
                p["continuation"]["purpose"]
                    .as_str()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .or_else(|| {
                        p["continuation"]["reason"]
                            .as_str()
                            .map(str::trim)
                            .filter(|r| !r.is_empty())
                    })
            });
            let doing = intent.map_or_else(
                || "Preparing next step…".into(),
                |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
            );
            active_phase_detail = Some(if part.is_some_and(|p| p["accepted"] != true) {
                "Considering invitation".to_owned()
            } else {
                "Preparing next step".to_owned()
            });
            (NowState::Thinking, doing)
        } else if *retired {
            (NowState::Retired, "Retired".into())
        } else if let Some(p) = part {
            let purpose = p["continuation"]["purpose"]
                .as_str()
                .map(str::trim)
                .filter(|r| !r.is_empty());
            let reason = p["continuation"]["reason"]
                .as_str()
                .map(str::trim)
                .filter(|r| !r.is_empty());
            let intent = purpose.or(reason);
            let cont_kind = s(&p["continuation"], "kind");
            let p_work = s(p, "work");
            if p["declined"] == true {
                let why = p["decline_reason"]
                    .as_str()
                    .or_else(|| p["declined_reason"].as_str())
                    .or(reason)
                    .map(str::trim)
                    .filter(|r| !r.is_empty());
                (
                    NowState::Declined,
                    why.map_or_else(
                        || "Declined invitation".into(),
                        |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                    ),
                )
            } else if p["departure"].is_string() || p["departure"].is_object() {
                let why = p["departure"]["reason"]
                    .as_str()
                    .or_else(|| p["departure_reason"].as_str())
                    .or(reason)
                    .map(str::trim)
                    .filter(|r| !r.is_empty());
                (
                    NowState::Departed,
                    why.map_or_else(
                        || "Departed from this work".into(),
                        |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                    ),
                )
            } else if !p["closed_by_activity"].is_null() || !self.open_works.contains(p_work) {
                if matches!(cont_kind, "stop" | "stopped") {
                    (
                        NowState::Stopped,
                        reason.or(purpose).map_or_else(
                            || "Stopped on this work".into(),
                            |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                        ),
                    )
                } else {
                    (
                        NowState::Idle,
                        reason.or(purpose).map_or_else(
                            || "Activity ended".into(),
                            |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                        ),
                    )
                }
            } else if matches!(cont_kind, "stop" | "stopped") && p["pending_resume"].is_null() {
                (
                    NowState::Stopped,
                    reason.or(purpose).map_or_else(
                        || "Stopped on this work".into(),
                        |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                    ),
                )
            } else if let Some(ctrl) = held_control(id, p_work) {
                if matches!(cont_kind, "wait" | "waiting") {
                    waiting_on = reason
                        .or(purpose)
                        .map(|r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)))
                        .filter(|r| !r.is_empty());
                }
                let failed_summary = ctrl["last_failed_call"]["summary"]
                    .as_str()
                    .map(str::trim)
                    .filter(|r| !r.is_empty());
                let reason_str = failed_summary.or_else(|| {
                    let r = s(ctrl, "reason").trim();
                    (!r.is_empty()).then_some(r)
                });
                pause_reason = reason_str.map(|r| clip(r, 200));
                paused_at = ctrl["updated"].as_i64().filter(|&ts| ts > 0);
                let is_canceled = s(ctrl, "state") == "canceled";
                // Preserve each persona's authentic suspended craft / wait / stance line
                // on global and non-failure holds; `pause_reason` carries the hold banner/tooltip.
                let underlying_doing = if p["accepted"] != true {
                    Some(if *epoch == 0 {
                        "Birth Sanctum · Awaiting initialization before weighing invite".to_owned()
                    } else {
                        "Weighing invitation to join".to_owned()
                    })
                } else if matches!(cont_kind, "wait" | "waiting") {
                    waiting_on
                        .clone()
                        .filter(|t| !is_runtime_bookkeeping_text(t))
                        .or_else(|| stance.clone())
                        .or_else(|| next_step.clone())
                        .or_else(|| last_line.clone())
                } else {
                    intent
                        .filter(|r| !is_runtime_bookkeeping_text(r))
                        .map(|r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)))
                        .filter(|r| !r.is_empty())
                        .or_else(|| stance.clone())
                        .or_else(|| next_step.clone())
                        .or_else(|| last_line.clone())
                };
                let default_hold = || {
                    if is_canceled {
                        "Scheduling canceled".into()
                    } else {
                        "Scheduling paused".into()
                    }
                };
                let line = if failed_summary.is_some() {
                    pause_reason.clone().unwrap_or_else(default_hold)
                } else {
                    underlying_doing
                        .or_else(|| pause_reason.clone())
                        .unwrap_or_else(default_hold)
                };
                (
                    if is_canceled {
                        NowState::Canceled
                    } else {
                        NowState::Paused
                    },
                    line,
                )
            } else if p["pending_resume"].is_object() {
                (
                    NowState::Ready,
                    purpose.map_or_else(
                        || "Resume requested".into(),
                        |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                    ),
                )
            } else if p["accepted"] != true {
                let line = if *epoch == 0 {
                    "Birth Sanctum · Initializing character before weighing invite".into()
                } else {
                    "Weighing invitation to join".into()
                };
                (NowState::Invited, line)
            } else {
                match cont_kind {
                    "wait" | "waiting" => {
                        waiting_on = reason
                            .or(purpose)
                            .map(|r| {
                                sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names))
                            })
                            .filter(|r| !r.is_empty());
                        let line = waiting_on.clone().unwrap_or_else(|| "Chose to wait".into());
                        (NowState::Waiting, line)
                    }
                    "ready" => (
                        NowState::Ready,
                        intent.map_or_else(
                            || "Ready to continue".into(),
                            |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                        ),
                    ),
                    "stop" | "stopped" => (
                        NowState::Stopped,
                        reason.or(purpose).map_or_else(
                            || "Stopped on this work".into(),
                            |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                        ),
                    ),
                    _ => (
                        NowState::Idle,
                        intent.map_or_else(
                            || "Participating".into(),
                            |r| sanitize_stage_text_with_assets(r, 200, Some(&self.asset_names)),
                        ),
                    ),
                }
            }
        } else if scope_work.is_some_and(|wid| !self.open_works.contains(wid)) {
            (NowState::Idle, "Activity ended".into())
        } else if let Some(ctrl) = held_control(id, work.as_deref().unwrap_or("")).filter(|c| {
            s(c, "scope").strip_prefix("persona:") == Some(id.as_str())
        }) {
            let reason_str = ctrl["last_failed_call"]["summary"]
                .as_str()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .or_else(|| {
                    let r = s(ctrl, "reason").trim();
                    (!r.is_empty()).then_some(r)
                });
            pause_reason = reason_str.map(|r| clip(r, 200));
            paused_at = ctrl["updated"].as_i64().filter(|&ts| ts > 0);
            let is_canceled = s(ctrl, "state") == "canceled";
            let line = pause_reason.clone().unwrap_or_else(|| {
                if is_canceled {
                    "Scheduling canceled".into()
                } else {
                    "Scheduling paused".into()
                }
            });
            (
                if is_canceled {
                    NowState::Canceled
                } else {
                    NowState::Paused
                },
                line,
            )
        } else if scope_work.is_some() {
            (NowState::Idle, "Not active on this work".into())
        } else {
            let ended = mine.iter().any(|p| !self.open_works.contains(s(p, "work")));
            (
                NowState::Idle,
                if ended {
                    "No open work".into()
                } else {
                    "Quiet in hallway · not invited yet".into()
                },
            )
        };
        let doing = if let Some(r) = self.recovery.get(id).filter(|r| {
            matches!(state, NowState::Ready | NowState::Waiting)
                && scope_work.is_none_or(|sw| {
                    let rw = s(r, "work");
                    rw.is_empty() || rw == sw
                })
        }) {
            let cause = s(r, "cause");
            let secs = r["not_before_unix"]
                .as_i64()
                .unwrap_or(0)
                .saturating_sub(now_unix);
            let is_local = provider_route == "Local LLM";
            let is_colab =
                matches!(provider_route.as_str(), "Google Colab CLI" | "Google Colab");
            let timing = (secs > 0).then(|| format!("{secs}s"));
            let prefix = match cause {
                "provider_overload" => {
                    let base_msg = if is_colab {
                        "Colab server busy"
                    } else if is_local {
                        "Local server busy"
                    } else {
                        "Provider busy"
                    };
                    Some(match timing {
                        Some(t) => format!("{base_msg} · {t}"),
                        None => base_msg.to_owned(),
                    })
                }
                "network" => {
                    let base_msg = if is_colab {
                        "Reconnecting Colab bridge"
                    } else if is_local {
                        "Retrying local server"
                    } else {
                        "Reconnecting"
                    };
                    Some(match timing {
                        Some(t) => format!("{base_msg} · {t}"),
                        None => base_msg.to_owned(),
                    })
                }
                "gateway_http" => {
                    let status = r["http_status"]
                        .as_u64()
                        .map(|st| format!(" (HTTP {st})"))
                        .unwrap_or_default();
                    let base_msg = if is_colab {
                        format!("Retrying Colab server{status}")
                    } else if is_local {
                        format!("Retrying local server{status}")
                    } else {
                        format!("Server error{status}")
                    };
                    Some(match timing {
                        Some(t) => format!("{base_msg} · {t}"),
                        None => format!("{base_msg} · retrying"),
                    })
                }
                "rate_limit" => {
                    let base_msg = if is_colab {
                        "Colab quota / rate limit"
                    } else {
                        "Rate limited"
                    };
                    Some(match timing {
                        Some(t) => format!("{base_msg} · {t}"),
                        None => format!("{base_msg} · retrying"),
                    })
                }
                _ => None,
            };
            match prefix {
                Some(p) if doing.is_empty() || doing == "Ready to continue" => p,
                Some(p) => format!("{p} · {doing}"),
                None => doing,
            }
        } else {
            doing
        };

        // Character / Mind projection: strictly scoped to `scope_work` when set;
        // otherwise primary work first, then other open/recent works.
        let ordered_parts: Vec<&Value> = if scope_work.is_some() {
            part.into_iter().collect()
        } else {
            let mut list: Vec<&Value> = mine.iter().collect();
            list.sort_by_key(|p| {
                let w = s(p, "work");
                let is_primary = work.as_deref() == Some(w);
                let is_open = self.open_works.contains(w);
                let last_seq = self.work_last_seq.get(w).copied().flatten();
                (
                    !is_primary,
                    !is_open,
                    std::cmp::Reverse(last_seq),
                    std::cmp::Reverse(p["turn"].as_u64().unwrap_or(0)),
                )
            });
            list
        };
        let baseline = self.baselines.get(id);
        let contextual_eval: Option<&Evaluation> = resolve_live_contextual_eval(
            &ordered_parts,
            id,
            baseline,
            &self.evaluations,
            &self.appraisal_provenance,
            &self.open_works,
            scope_work.is_some(),
        );
        let (live_eval, eval_basis) = match (contextual_eval, baseline) {
            (Some(ev), _) => (Some(ev), "Contextual".to_owned()),
            (None, Some(base_ev)) => (Some(base_ev), "Baseline".to_owned()),
            (None, None) => (None, "Pending".to_owned()),
        };
        let radar_base = base.radar_base.clone();
        let radar_live = match (contextual_eval, baseline) {
            (Some(ev), _) => radar_points(ev),
            (None, Some(_)) => base.radar_base.clone(),
            (None, None) => Vec::new(),
        };
        let top_drives: Vec<DriveChip> = live_eval
            .map(|ev| {
                widgets::top_salient_drives(ev, contextual_eval.and(baseline), 5)
                    .into_iter()
                    .map(|(axis_id, val, delta)| {
                        let delta_f32 = delta as f32;
                        DriveChip {
                            label: title(&axis_id),
                            id: axis_id,
                            value: clamp_unit_finite(val as f32),
                            delta: if delta_f32.is_finite() {
                                delta_f32
                            } else {
                                0.0_f32
                            },
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let vad_channels = contextual_eval.and_then(eval_vad_partial);
        let vad = vad_channels.map(|[v, a, d]| {
            [v.unwrap_or(0.0_f32), a.unwrap_or(0.0_f32), d.unwrap_or(0.0_f32)]
        });
        let owned_outcomes: Vec<String> = match scope_work {
            Some(wid) => self
                .outcomes_by_owner
                .get(id)
                .map(|list| {
                    list.iter()
                        .filter(|r| {
                            self.outcome_idx
                                .get(r.as_str())
                                .and_then(|&i| self.outcomes.get(i))
                                .is_some_and(|o| o.work == wid)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            None => self
                .outcomes_by_owner
                .get(id)
                .cloned()
                .unwrap_or_default(),
        };
        let active_outcome_id = owned_outcomes
            .iter()
            .filter_map(|r| self.outcome_idx.get(r).and_then(|&i| self.outcomes.get(i)))
            .filter(|o| !outcome_is_complete(o) && !outcome_is_withdrawn(o))
            .min_by_key(|o| {
                let on_active_work = work.as_deref() == Some(o.work.as_str());
                let in_progress = matches!(
                    o.state.as_str(),
                    "in_progress" | "active" | "working" | "partial"
                );
                (!on_active_work, !in_progress)
            })
            .map(|o| o.reference.clone());
        let owned_deliveries: Vec<String> = match scope_work {
            Some(wid) => self
                .deliveries_by_owner
                .get(id)
                .map(|list| {
                    list.iter()
                        .filter(|r| {
                            self.delivery_idx
                                .get(r.as_str())
                                .and_then(|&i| self.deliveries.get(i))
                                .is_some_and(|d| d.work == wid)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            None => self
                .deliveries_by_owner
                .get(id)
                .cloned()
                .unwrap_or_default(),
        };
        let recent_tools: Vec<String> = match effective_work {
            Some(wid) => self
                .recent_tools_by_work
                .get(&(wid.to_owned(), id.clone()))
                .map(|trail| trail.iter().map(|(_, name)| name.clone()).collect())
                .unwrap_or_default(),
            None => self
                .recent_tools
                .get(id)
                .map(|trail| trail.iter().map(|(_, name)| name.clone()).collect())
                .unwrap_or_default(),
        };
        let peers: Vec<PeerLink> = match scope_work {
            Some(wid) => self
                .peers_by_work_persona
                .get(&(wid.to_owned(), id.clone()))
                .cloned()
                .unwrap_or_default(),
            None => self
                .peers_by_persona
                .get(id)
                .cloned()
                .unwrap_or_default(),
        };
        // Scope rejections strictly per `(work, actor)` so a rejection on an
        // unrelated older work never bleeds into the persona's active work.
        let rejection_acc: Option<&RejectionAcc> = match work.as_deref() {
            Some(active_work) => self
                .rejections_by_work
                .get(&(active_work.to_owned(), id.clone()))
                .filter(|acc| acc.count() > 0),
            None => mine
                .iter()
                .filter(|p| {
                    p["declined"] != true
                        && p["departure"].is_null()
                        && p["closed_by_activity"].is_null()
                })
                .map(|p| s(p, "work"))
                .filter(|w| !w.is_empty() && self.open_works.contains(*w))
                .filter_map(|w| self.rejections_by_work.get(&(w.to_owned(), id.clone())))
                .filter(|acc| acc.count() > 0)
                .max_by_key(|acc| (acc.count(), acc.last_seq())),
        };
        let (consecutive_rejections, last_rejection_seq, last_rejection_reason) =
            if state == NowState::Retired {
                (0, None, None)
            } else {
                rejection_acc.map_or((0, None, None), RejectionAcc::snapshot)
            };
        let live = state.is_live();
        let color = base.color;
        let mut sigil = design::PersonaSigilSpec::seeded(id);
        sigil.inclinations = match (contextual_eval, baseline) {
            (Some(ev), _) => eval_sigil_axes(ev, &radar_live),
            (None, Some(_)) => base.sigil_base,
            (None, None) => None,
        };
        sigil.baseline = base.sigil_base;
        sigil.epoch = *epoch;
        sigil.vad = vad;
        sigil.contextual = eval_basis == "Contextual";
        sigil.active = live;
        sigil.focus = if !live {
            design::SigilFocus::Calm
        } else if state == NowState::Acting {
            design::SigilFocus::ThinkingSelf
        } else {
            match active_phase_detail.as_deref() {
                Some("Composing" | "To Peer") => design::SigilFocus::AddressingPeer,
                _ => design::SigilFocus::ThinkingSelf,
            }
        };
        let open_dev_questions = self
            .open_dev_questions_by_persona
            .get(id)
            .copied()
            .unwrap_or(0);
        let homeostasis_rfc_count = self
            .homeostasis_rfcs_by_persona
            .get(id)
            .map_or(0, BTreeSet::len);
        let (proof_badge, proof_regressed) = self
            .proof_badge_by_persona
            .get(id)
            .map(|(lbl, reg)| (Some(lbl.clone()), *reg))
            .unwrap_or((None, false));
        PersonaNow {
            id: id.clone(),
            label: label.clone(),
            epoch: *epoch,
            model: model.clone(),
            provider_route: provider_route.clone(),
            active_call_model,
            active_workcell,
            recent_workcell,
            live,
            state,
            doing,
            work,
            waiting_on,
            pause_reason,
            paused_at,
            consecutive_rejections,
            last_rejection_seq,
            last_rejection_reason,
            next_step,
            remaining,
            draft,
            live_draft,
            live_reasoning,
            live_reply,
            live_peer_text,
            live_peer_target,
            live_kind,
            draft_truncated,
            call_id,
            call_stage,
            stream_bytes,
            stream_observed_at,
            call_started_at,
            tool,
            tool_target,
            tool_queued,
            active_phase_detail,
            recent_tools,
            active_outcome_id,
            turn,
            works: works.to_vec(),
            outcomes: owned_outcomes,
            deliveries: owned_deliveries,
            peers,
            stance,
            top_drives,
            vad,
            vad_channels,
            open_dev_questions,
            homeostasis_rfc_count,
            proof_badge,
            proof_regressed,
            radar_live,
            radar_base,
            eval_basis,
            last_created,
            last_line,
            sigil,
            color,
        }
    }
}

#[cfg(test)]
impl PersonaNow {
    pub(crate) fn test_fixture(id: &str, state: NowState) -> Self {
        Self {
            id: id.to_owned(),
            label: id.to_owned(),
            epoch: 1,
            model: String::new(),
            provider_route: String::new(),
            active_call_model: None,
            active_workcell: None,
            recent_workcell: None,
            state,
            doing: String::new(),
            work: None,
            waiting_on: None,
            pause_reason: None,
            paused_at: None,
            consecutive_rejections: 0,
            last_rejection_seq: None,
            last_rejection_reason: None,
            next_step: None,
            remaining: Vec::new(),
            draft: None,
            live_draft: None,
            live_reasoning: None,
            live_reply: None,
            live_peer_text: None,
            live_peer_target: None,
            live_kind: None,
            draft_truncated: false,
            call_id: None,
            call_stage: String::new(),
            stream_bytes: 0,
            stream_observed_at: None,
            call_started_at: None,
            tool: None,
            tool_target: None,
            tool_queued: false,
            active_phase_detail: None,
            recent_tools: Vec::new(),
            active_outcome_id: None,
            live: state.is_live(),
            turn: 0,
            works: Vec::new(),
            outcomes: Vec::new(),
            deliveries: Vec::new(),
            peers: Vec::new(),
            stance: None,
            top_drives: Vec::new(),
            vad: None,
            vad_channels: None,
            open_dev_questions: 0,
            homeostasis_rfc_count: 0,
            proof_badge: None,
            proof_regressed: false,
            radar_live: Vec::new(),
            radar_base: Vec::new(),
            eval_basis: "Pending".to_owned(),
            last_created: None,
            last_line: None,
            sigil: design::PersonaSigilSpec::seeded(id),
            color: theme::persona_color(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_personas::neural::live::{ReplyDraft, RunScope, RunnerSession};
    use serde_json::json;

    fn make_artifact(
        name: &str,
        size: Option<u64>,
        media: &str,
        blob: Option<&str>,
    ) -> DeliveryArtifact {
        DeliveryArtifact {
            reference: format!("asset:{name}@1"),
            name: name.to_owned(),
            path: format!("deliverables/{name}"),
            badge: "FILE",
            color: [120, 120, 120],
            size,
            media: media.to_owned(),
            revision: Some(1),
            blob: blob.map(str::to_owned),
        }
    }

    #[test]
    fn primary_report_artifact_index_prefers_markdown_report_and_preserves_blob() {
        assert_eq!(primary_report_artifact_index(&[]), 0);

        let single = [make_artifact("raw.json", Some(128), "application/json", Some("sha256:raw"))];
        assert_eq!(primary_report_artifact_index(&single), 0);

        let artifacts = vec![
            make_artifact("trace.log", Some(8192), "text/plain", Some("sha256:log")),
            make_artifact(
                "raw_metrics.json",
                Some(4096),
                "application/json",
                Some("sha256:json"),
            ),
            make_artifact(
                "empty_report.md",
                Some(0),
                "text/markdown",
                Some("sha256:empty"),
            ),
            make_artifact("notes.md", Some(1024), "text/markdown", Some("sha256:notes")),
            make_artifact(
                "final_report.md",
                Some(512),
                "text/markdown",
                Some("sha256:report-blob"),
            ),
        ];
        let idx = primary_report_artifact_index(&artifacts);
        assert_eq!(idx, 4);
        assert_eq!(artifacts[idx].name, "final_report.md");
        assert_eq!(artifacts[idx].blob.as_deref(), Some("sha256:report-blob"));

        // `resolve_delivery_artifact` preserves non-empty blobs from asset metadata,
        // normalizes empty blobs to `None`, and extracts direct `object:` blob refs.
        let mut asset_meta = BTreeMap::new();
        asset_meta.insert(
            "asset:report@2",
            (
                "reports/final_report.md",
                Some(512),
                "text/markdown",
                Some(2),
                Some("sha256:report-blob"),
            ),
        );
        asset_meta.insert(
            "asset:aux@1",
            ("raw/data.json", Some(2048), "application/json", Some(1), Some("")),
        );

        let resolved_report = resolve_delivery_artifact("asset:report@2", &asset_meta);
        assert_eq!(resolved_report.name, "final_report.md");
        assert_eq!(resolved_report.blob.as_deref(), Some("sha256:report-blob"));
        assert_eq!(resolved_report.revision, Some(2));

        let resolved_aux = resolve_delivery_artifact("asset:aux@1", &asset_meta);
        assert_eq!(resolved_aux.name, "data.json");
        assert_eq!(resolved_aux.blob, None);

        let resolved_object = resolve_delivery_artifact("object:sha256:direct-obj", &asset_meta);
        assert_eq!(resolved_object.blob.as_deref(), Some("sha256:direct-obj"));

        let resolved_list = vec![resolved_aux, resolved_report];
        let best = primary_report_artifact_index(&resolved_list);
        assert_eq!(best, 1);
        assert_eq!(
            resolved_list[best].blob.as_deref(),
            Some("sha256:report-blob")
        );
    }

    fn make_progress(observed_at: i64, stream_bytes: u64) -> Progress {
        let mut p = Progress::default();
        p.observed_at = observed_at;
        p.stream_bytes = stream_bytes;
        p
    }

    #[test]
    fn stale_workcell_liveness_gating_excludes_completed_and_stale_streams() {
        let now_unix = 2_000_000_000i64;
        assert!(!stream_is_fresh(&make_progress(0, 0), now_unix));
        assert!(stream_is_fresh(
            &make_progress(now_unix - STALE_STREAM_LIVENESS_SECS, 0),
            now_unix,
        ));
        assert!(!stream_is_fresh(
            &make_progress(now_unix - STALE_STREAM_LIVENESS_SECS - 1, 0),
            now_unix,
        ));

        let completed_task = data::DelegatedTaskSummary {
            task_id: "wc-completed".to_owned(),
            work: "w1".to_owned(),
            actor: "ada".to_owned(),
            surface: "codex".to_owned(),
            status: "completed".to_owned(),
            lease_expires_at: 0,
            updated: now_unix,
            ..Default::default()
        };
        let expired_lease_task = data::DelegatedTaskSummary {
            task_id: "wc-expired".to_owned(),
            work: "w1".to_owned(),
            actor: "solis".to_owned(),
            surface: "codex".to_owned(),
            status: "running".to_owned(),
            lease_expires_at: 1,
            updated: 1,
            ..Default::default()
        };
        let stale_running_task = data::DelegatedTaskSummary {
            task_id: "wc-stale".to_owned(),
            work: "w1".to_owned(),
            actor: "vale".to_owned(),
            surface: "codex".to_owned(),
            status: "running".to_owned(),
            lease_expires_at: 0,
            updated: now_unix - 120,
            ..Default::default()
        };
        let fresh_running_task = data::DelegatedTaskSummary {
            task_id: "wc-fresh".to_owned(),
            work: "w1".to_owned(),
            actor: "tavi".to_owned(),
            surface: "codex".to_owned(),
            status: "running".to_owned(),
            lease_expires_at: 0,
            updated: now_unix - 10,
            ..Default::default()
        };

        let mut streams = BTreeMap::new();
        streams.insert(
            "workcell:w1:vale".to_owned(),
            Progress::workcell_placeholder(
                "wc-stale",
                "codex",
                now_unix - 120,
                "Old stalled output".to_owned(),
            ),
        );
        streams.insert(
            "workcell:w1:tavi".to_owned(),
            Progress::workcell_placeholder(
                "wc-fresh",
                "codex",
                now_unix - 5,
                "Streaming fresh output".to_owned(),
            )
            .with_workcell_model(Some("gpt-5.4".to_owned()), Some("GPT-5.4".to_owned())),
        );
        streams.insert(
            "workcell:w1:ghost".to_owned(),
            Progress::workcell_placeholder(
                "wc-ghost",
                "codex",
                now_unix - 90,
                "Orphan stale stream".to_owned(),
            ),
        );
        streams.insert(
            "workcell:w1:nova".to_owned(),
            Progress::workcell_placeholder(
                "wc-nova",
                "codex",
                now_unix - 4,
                "Orphan fresh stream".to_owned(),
            ),
        );

        let tasks = vec![
            completed_task,
            expired_lease_task,
            stale_running_task,
            fresh_running_task,
        ];

        // When no runner session is observed, completed, expired-lease, and stale-stream
        // workcells must NOT report as active; only fresh-stream workcells qualify.
        let active_no_runner = collect_active_workcells(&tasks, &streams, false, now_unix);
        let active_ids: Vec<&str> = active_no_runner
            .iter()
            .map(|w| w.task_id.as_str())
            .collect();
        assert_eq!(active_ids.len(), 2);
        assert!(active_ids.contains(&"wc-fresh"));
        assert!(active_ids.contains(&"wc-nova"));
        assert!(!active_ids.contains(&"wc-completed"));
        assert!(!active_ids.contains(&"wc-expired"));
        assert!(!active_ids.contains(&"wc-stale"));
        assert!(!active_ids.contains(&"wc-ghost"));

        let fresh_wc = active_no_runner
            .iter()
            .find(|w| w.task_id == "wc-fresh")
            .expect("fresh task should be present");
        assert_eq!(fresh_wc.model_id.as_deref(), Some("gpt-5.4"));
        assert_eq!(fresh_wc.model_name.as_deref(), Some("GPT-5.4"));

        // Even with a live runner, completed and expired-lease tasks are still excluded.
        let active_with_runner = collect_active_workcells(&tasks, &streams, true, now_unix);
        assert!(active_with_runner.iter().all(|w| w.task_id != "wc-completed"));
        assert!(active_with_runner.iter().all(|w| w.task_id != "wc-expired"));
    }

    #[test]
    fn stream_signature_and_builder_noop_cache_and_stale_expiry() {
        let mut streams = BTreeMap::new();
        let now = ai_personas::neural::now().max(1_700_000_000);
        assert_eq!(stream_quick_summary(&streams, now), (0, 0, 0));

        let mut prog = Progress::workcell_placeholder(
            "wc-1",
            "codex",
            now.saturating_sub(2),
            "Investigating cache".to_owned(),
        );
        prog.stream_bytes = 256;
        prog.reply_draft = Some(ReplyDraft {
            text: "Draft A".to_owned(),
            truncated: false,
        });
        streams.insert("workcell:w1:ada".to_owned(), prog);

        assert_eq!(stream_quick_summary(&streams, now), (1, 1, 256));
        let captured = capture_streams(&streams, now);
        assert!(streams_match(&captured, &streams, now));

        // Heartbeat-only observed_at bump within the freshness window does NOT invalidate cache.
        streams.get_mut("workcell:w1:ada").unwrap().observed_at = now;
        assert_eq!(stream_quick_summary(&streams, now), (1, 1, 256));
        assert!(streams_match(&captured, &streams, now));

        // Mutating stream_bytes, reply_draft, or live_preview invalidates the signature.
        streams.get_mut("workcell:w1:ada").unwrap().stream_bytes = 512;
        assert!(!streams_match(&captured, &streams, now));
        streams.get_mut("workcell:w1:ada").unwrap().stream_bytes = 256;
        assert!(streams_match(&captured, &streams, now));

        streams.get_mut("workcell:w1:ada").unwrap().reply_draft = Some(ReplyDraft {
            text: "Draft B".to_owned(),
            truncated: true,
        });
        assert!(!streams_match(&captured, &streams, now));
        streams.get_mut("workcell:w1:ada").unwrap().reply_draft = Some(ReplyDraft {
            text: "Draft A".to_owned(),
            truncated: false,
        });
        assert!(streams_match(&captured, &streams, now));

        // RunnerKey equality detects observed worker & finishing transitions.
        let obs_none = RunnerObservation::Unobserved;
        let obs_live = RunnerObservation::Observed {
            session: RunnerSession {
                id: "sess-1".to_owned(),
                scope: RunScope::Workspace,
                watch: false,
                started_at: now,
                process_id: 42,
            },
            workers: BTreeMap::from([("ada".to_owned(), "w1".to_owned())]),
            finish_requested_by: None,
        };
        let key_none = RunnerKey::from_observation(&obs_none);
        assert!(key_none.matches(&obs_none));
        assert!(!key_none.matches(&obs_live));
        assert!(RunnerKey::from_observation(&obs_live).matches(&obs_live));

        // Builder O(1) no-op cache short-circuits unchanged ticks and empty backfill ticks.
        let snap = data::Snapshot {
            status: json!({
                "personas": [
                    { "body": { "id": "ada", "label": "Ada", "epoch": 1 } }
                ],
                "work": [
                    { "body": { "id": "w1", "phase": "open", "kind": "task", "original_need": "Verify cache" } }
                ],
                "participation": [
                    { "body": { "persona": "ada", "work": "w1", "accepted": true, "turn": 1 } }
                ]
            }),
            ..Default::default()
        };

        let mut builder = Builder::default();
        let m1 = builder.build(Some(&snap), &obs_none, &streams);
        assert_eq!(m1.pulse.live, 1);
        assert_eq!(m1.active_workcells.len(), 1);

        let m2 = builder.build(None, &obs_none, &streams);
        assert!(Arc::ptr_eq(&m1, &m2));

        // Heartbeat-only observed_at touch within the fresh window keeps cached StageModel.
        streams.get_mut("workcell:w1:ada").unwrap().observed_at = now.saturating_sub(1);
        let m_hb = builder.build(None, &obs_none, &streams);
        assert!(Arc::ptr_eq(&m1, &m_hb));

        let noop_backfill = data::Snapshot {
            is_backfill_only: true,
            hydration: snap.hydration.clone(),
            ..Default::default()
        };
        let m3 = builder.build(Some(&noop_backfill), &obs_none, &streams);
        assert!(Arc::ptr_eq(&m1, &m3));

        // Stream byte delta invalidates the cached StageModel.
        streams.get_mut("workcell:w1:ada").unwrap().stream_bytes = 512;
        let m4 = builder.build(None, &obs_none, &streams);
        assert!(!Arc::ptr_eq(&m1, &m4));
        assert_eq!(m4.pulse.live, 1);

        // Once wall time ages a stream past `STALE_STREAM_LIVENESS_SECS` without any
        // runner alive, `stale_expiry_needed` bypasses the no-op cache and clears liveness.
        let stale_ts = now.saturating_sub(STALE_STREAM_LIVENESS_SECS + 30);
        streams.get_mut("workcell:w1:ada").unwrap().observed_at = stale_ts;
        builder.last_stream_summary = stream_quick_summary(&streams, now);
        builder.last_streams = capture_streams(&streams, now);
        let m5 = builder.build(None, &obs_none, &streams);
        assert!(!Arc::ptr_eq(&m4, &m5));
        assert_eq!(m5.pulse.live, 0);
        assert!(m5.active_workcells.is_empty());
        assert!(!m5.persona("ada").expect("ada present").state.is_live());
    }

    #[test]
    fn persona_base_cache_rebuilds_and_invalidates_across_snapshots() {
        let snap1 = data::Snapshot {
            status: json!({
                "personas": [
                    { "body": { "id": "ada", "label": "Ada", "epoch": 1 } },
                    { "body": { "id": "solis", "label": "Solis", "epoch": 2 } }
                ]
            }),
            ..Default::default()
        };
        let empty_streams = BTreeMap::new();
        let mut builder = Builder::default();

        let m1 = builder.build(Some(&snap1), &RunnerObservation::Unobserved, &empty_streams);
        assert_eq!(m1.records_generation, 1);
        assert_eq!(builder.persona_base_cache.len(), 2);
        assert!(builder.persona_base_cache.contains_key("ada"));
        assert!(builder.persona_base_cache.contains_key("solis"));
        assert_eq!(
            m1.persona("ada").expect("ada present").color,
            builder.persona_base_cache["ada"].color
        );
        assert_eq!(
            m1.persona("solis").expect("solis present").color,
            builder.persona_base_cache["solis"].color
        );

        // Stream-only tick reuses `persona_base_cache` without bumping `records_generation`.
        let mut streams2 = BTreeMap::new();
        streams2.insert(
            "call-1".to_owned(),
            make_progress(ai_personas::neural::now().max(1_700_000_000), 64),
        );
        let m2 = builder.build(None, &RunnerObservation::Unobserved, &streams2);
        assert_eq!(m2.records_generation, 1);
        assert_eq!(builder.persona_base_cache.len(), 2);

        // A fresh snapshot dropping `"ada"` and adding `"vale"` invalidates old cache entries
        // and populates the new cohort color.
        let snap2 = data::Snapshot {
            status: json!({
                "personas": [
                    { "body": { "id": "solis", "label": "Solis", "epoch": 2 } },
                    { "body": { "id": "vale", "label": "Vale", "epoch": 1 } }
                ]
            }),
            ..Default::default()
        };
        let m3 = builder.build(Some(&snap2), &RunnerObservation::Unobserved, &streams2);
        assert_eq!(m3.records_generation, 2);
        assert_eq!(builder.persona_base_cache.len(), 2);
        assert!(!builder.persona_base_cache.contains_key("ada"));
        assert!(builder.persona_base_cache.contains_key("solis"));
        assert!(builder.persona_base_cache.contains_key("vale"));
        assert!(m3.persona("ada").is_none());
        assert_eq!(
            m3.persona("vale").expect("vale present").color,
            builder.persona_base_cache["vale"].color
        );
    }

    #[test]
    fn primary_report_artifact_index_prefers_master_shortlist_over_larger_analysis_sub_audit() {
        let mut sub_audit_analysis = make_artifact(
            "sub_audit_analysis.md",
            Some(64_000),
            "text/markdown",
            Some("sha256:sub-audit"),
        );
        sub_audit_analysis.path = "reports/sub_audit_analysis.md".to_owned();

        let mut sub_audit_final = make_artifact(
            "sub_audit_final.md",
            Some(48_000),
            "text/markdown",
            Some("sha256:sub-final"),
        );
        sub_audit_final.path = "reports/sub_audit_final.md".to_owned();

        let mut master_shortlist = make_artifact(
            "unpublished_accomplishments_shortlist.md",
            Some(12_000),
            "text/markdown",
            Some("sha256:shortlist"),
        );
        master_shortlist.path = "reports/unpublished_accomplishments_shortlist.md".to_owned();

        let artifacts = vec![sub_audit_analysis, sub_audit_final, master_shortlist];
        let idx = primary_report_artifact_index(&artifacts);
        assert_eq!(idx, 2);
        assert_eq!(
            artifacts[idx].path,
            "reports/unpublished_accomplishments_shortlist.md"
        );
    }

    #[test]
    fn builder_bounds_delivery_checks_and_broadcast_user_talk_applied() {
        let mut builder = Builder::default();
        for seq in 1..=50_i64 {
            builder.record_delivery_check(
                "delivery:d1@1",
                DeliveryCheck {
                    seq,
                    passed: true,
                    purpose: format!("check {seq}"),
                    program: "cargo test".to_owned(),
                },
            );
        }
        let checks = builder.checks.get("delivery:d1@1").expect("checks present");
        assert_eq!(checks.len(), 32);
        assert_eq!(checks.first().unwrap().seq, 19);
        assert_eq!(checks.last().unwrap().seq, 50);

        // Older backfill check below the retained window is ignored.
        builder.record_delivery_check(
            "delivery:d1@1",
            DeliveryCheck {
                seq: 5,
                passed: false,
                purpose: "old".to_owned(),
                program: "test".to_owned(),
            },
        );
        let checks = builder.checks.get("delivery:d1@1").expect("checks present");
        assert_eq!(checks.len(), 32);
        assert_eq!(checks.first().unwrap().seq, 19);

        // Seed timeline starting at seq 200 and verify stale broadcast entries (> 256) are pruned.
        let snap = data::Snapshot {
            events: vec![json!({
                "event": 200,
                "created": 1_700_000_200,
                "kind": "message",
                "work": "w1",
                "actor": "ada",
                "target": "solis",
                "body": { "text": "hello" }
            })],
            ..Default::default()
        };
        let _ = builder.build(Some(&snap), &RunnerObservation::Unobserved, &BTreeMap::new());
        assert_eq!(builder.timeline.first().map(|e| e.seq), Some(200));
        for seq in 1..=300_i64 {
            builder
                .broadcast_user_talk_applied
                .insert((seq, "ada".to_owned()));
        }
        builder.prune_broadcast_user_talk_applied();
        assert_eq!(builder.broadcast_user_talk_applied.len(), 101);
        assert!(builder
            .broadcast_user_talk_applied
            .iter()
            .all(|(seq, _)| *seq >= 200));
    }

    #[test]
    fn clamp_unit_finite_guards_nan_and_infinity() {
        assert_eq!(clamp_unit_finite(f32::NAN), 0.0);
        assert_eq!(clamp_unit_finite(f32::INFINITY), 0.0);
        assert_eq!(clamp_unit_finite(f32::NEG_INFINITY), 0.0);
        assert_eq!(clamp_unit_finite(2.5), 1.0);
        assert_eq!(clamp_unit_finite(-2.5), -1.0);
        assert_eq!(clamp_unit_finite(0.35), 0.35);
    }

    #[test]
    fn builder_bounds_pending_invitation_responses_and_package_reviews() {
        let mut builder = Builder::default();

        // Per-key cap keeps only the newest MAX_PENDING_INVITATIONS_PER_KEY items.
        for seq in 1..=30_i64 {
            builder.record_pending_invitation_response(
                ("w1".to_owned(), "ada".to_owned()),
                seq,
                format!("resp {seq}"),
            );
        }
        let per_key = builder
            .pending_invitation_responses
            .get(&("w1".to_owned(), "ada".to_owned()))
            .expect("w1/ada entry retained");
        assert_eq!(per_key.len(), MAX_PENDING_INVITATIONS_PER_KEY);
        assert_eq!(per_key.first().map(|(s, _)| *s), Some(15));
        assert_eq!(per_key.last().map(|(s, _)| *s), Some(30));

        // Total-key cap evicts oldest keys when exceeding MAX_PENDING_INVITATION_KEYS.
        for i in 0..(MAX_PENDING_INVITATION_KEYS + 40) {
            builder.record_pending_invitation_response(
                (format!("w{i}"), "solis".to_owned()),
                100 + i as i64,
                format!("r{i}"),
            );
        }
        assert!(builder.pending_invitation_responses.len() <= MAX_PENDING_INVITATION_KEYS);
        assert!(!builder
            .pending_invitation_responses
            .contains_key(&("w1".to_owned(), "ada".to_owned())));

        // Package review queue also enforces per-key and total-key bounds.
        for i in 0..(MAX_PENDING_PACKAGE_REVIEW_KEYS + 25) {
            builder.record_pending_package_review_event(
                format!("review:{i}@1"),
                PendingPackageReviewEvent {
                    seq: 10 + i as i64,
                    work: "w1".to_owned(),
                    actor: "ada".to_owned(),
                    is_persona_actor: true,
                    has_delivery_link: false,
                    has_finding: false,
                    talk_counted: false,
                },
            );
        }
        assert!(builder.pending_package_review_events.len() <= MAX_PENDING_PACKAGE_REVIEW_KEYS);

        // Once timeline advances past seq 500, stale pending entries below 500 are pruned.
        let snap = data::Snapshot {
            events: vec![json!({
                "event": 500,
                "created": 1_700_000_500,
                "kind": "message",
                "work": "w1",
                "actor": "ada",
                "target": "solis",
                "body": { "text": "hello" }
            })],
            ..Default::default()
        };
        let _ = builder.build(Some(&snap), &RunnerObservation::Unobserved, &BTreeMap::new());
        assert!(builder.pending_invitation_responses.is_empty());
        assert!(builder.pending_package_review_events.is_empty());
    }

    #[test]
    fn shared_personas_reuses_clean_arcs_and_clean_works_across_stream_ticks() {
        let mut builder = Builder::default();
        let snap = data::Snapshot {
            status: json!({
                "personas": [
                    { "body": { "id": "ada", "label": "Ada", "epoch": 1 } },
                    { "body": { "id": "solis", "label": "Solis", "epoch": 1 } }
                ],
                "work": [
                    { "body": { "id": "w1", "phase": "open", "kind": "task", "original_need": "Work 1" } },
                    { "body": { "id": "w2", "phase": "open", "kind": "task", "original_need": "Work 2" } }
                ],
                "participation": [
                    { "body": { "persona": "ada", "work": "w1", "accepted": true, "turn": 1 } },
                    { "body": { "persona": "solis", "work": "w2", "accepted": true, "turn": 1 } }
                ]
            }),
            ..Default::default()
        };
        let now = ai_personas::neural::now().max(1_700_000_000);
        let mut streams1 = BTreeMap::new();
        let mut prog = Progress::workcell_placeholder(
            "wc-1",
            "codex",
            now.saturating_sub(2),
            "Working on w1".to_owned(),
        );
        prog.stream_bytes = 128;
        streams1.insert("workcell:w1:ada".to_owned(), prog);
        let m1 = builder.build(Some(&snap), &RunnerObservation::Unobserved, &streams1);

        let mut streams2 = BTreeMap::new();
        let mut prog2 = Progress::workcell_placeholder(
            "wc-1",
            "codex",
            now.saturating_sub(2),
            "Working on w1".to_owned(),
        );
        prog2.stream_bytes = 256;
        streams2.insert("workcell:w1:ada".to_owned(), prog2);
        let m2 = builder.build(None, &RunnerObservation::Unobserved, &streams2);

        let ada_i1 = m1.persona_idx["ada"];
        let ada_i2 = m2.persona_idx["ada"];
        let sol_i1 = m1.persona_idx["solis"];
        let sol_i2 = m2.persona_idx["solis"];
        // Clean persona reuses the exact same Arc<PersonaNow>.
        assert!(Arc::ptr_eq(
            m1.personas.get_arc(sol_i1).expect("solis arc m1"),
            m2.personas.get_arc(sol_i2).expect("solis arc m2")
        ));
        // Dirty persona is rebuilt with fresh stream_bytes.
        assert!(!Arc::ptr_eq(
            m1.personas.get_arc(ada_i1).expect("ada arc m1"),
            m2.personas.get_arc(ada_i2).expect("ada arc m2")
        ));
        assert_eq!(m2.personas[ada_i2].stream_bytes, 256);
        // Clean work w2 reuses its SharedPersonas Arc in O(1).
        assert!(m1.personas_by_work["w2"].ptr_eq(&m2.personas_by_work["w2"]));
    }

    fn make_test_eval(model: &str, features: &[(&str, Option<f64>)]) -> Evaluation {
        let mut map = BTreeMap::new();
        for (k, v) in features {
            map.insert(
                (*k).to_owned(),
                ai_personas::persona_model::FeatureValue {
                    value: *v,
                    evidence: Vec::new(),
                    interpretation: String::new(),
                },
            );
        }
        Evaluation {
            model: model.to_owned(),
            contract: "c".to_owned(),
            appraisal: ai_personas::persona_model::Appraisal {
                features: map,
                reconsideration: None,
            },
            hidden: Vec::new(),
            outputs: BTreeMap::new(),
        }
    }

    #[test]
    fn unscoped_stage_weather_never_leaks_stale_contextual_eval_from_dissolved_work() {
        let baseline = make_test_eval("model-e2", &[]);
        let stale_dissolved_ctx = make_test_eval("model-e2", &[("valence", Some(0.8))]);
        let primary_base_eval = make_test_eval("model-e2", &[]);
        let stale_old_epoch_eval = make_test_eval("model-e1", &[("valence", Some(-0.7))]);

        let mut evaluations = BTreeMap::new();
        evaluations.insert("object:primary-base".to_owned(), primary_base_eval);
        evaluations.insert("object:dissolved-ctx".to_owned(), stale_dissolved_ctx);
        evaluations.insert("object:old-epoch-ctx".to_owned(), stale_old_epoch_eval);

        let mut prov = BTreeMap::new();
        prov.insert(
            ("w-open".to_owned(), "ada".to_owned()),
            json!({"basis": "baseline"}),
        );
        prov.insert(
            ("w-dissolved".to_owned(), "ada".to_owned()),
            json!({"basis": "contextual"}),
        );

        let mut open_works = BTreeSet::new();
        open_works.insert("w-open".to_owned());

        let p_open = json!({"work": "w-open", "last_evaluation": "object:primary-base"});
        let p_dissolved = json!({"work": "w-dissolved", "last_evaluation": "object:dissolved-ctx"});
        let ordered = vec![&p_open, &p_dissolved];

        // Unscoped: primary open work is Baseline — must NEVER fall through to dissolved contextual eval!
        let unscoped = resolve_live_contextual_eval(
            &ordered,
            "ada",
            Some(&baseline),
            &evaluations,
            &prov,
            &open_works,
            false,
        );
        assert!(unscoped.is_none());

        // Unscoped when primary work itself is dissolved: must NOT surface as live unscoped weather.
        let dissolved_only = vec![&p_dissolved];
        assert!(resolve_live_contextual_eval(
            &dissolved_only,
            "ada",
            Some(&baseline),
            &evaluations,
            &prov,
            &open_works,
            false,
        )
        .is_none());

        // Explicitly scoped to dissolved work: allowed to inspect its recorded contextual weather.
        assert!(resolve_live_contextual_eval(
            &dissolved_only,
            "ada",
            Some(&baseline),
            &evaluations,
            &prov,
            &open_works,
            true,
        )
        .is_some());

        // Absent provenance with stale pre-epoch-switch model must be rejected.
        let p_stale_epoch = json!({"work": "w-open", "last_evaluation": "object:old-epoch-ctx"});
        let no_prov = BTreeMap::new();
        assert!(resolve_live_contextual_eval(
            &[&p_stale_epoch],
            "ada",
            Some(&baseline),
            &evaluations,
            &no_prov,
            &open_works,
            false,
        )
        .is_none());
    }

    #[test]
    fn partial_vad_extraction_preserves_one_and_two_channel_appraisals() {
        let one = make_test_eval("m", &[("valence", Some(0.5))]);
        assert_eq!(eval_vad_partial(&one), Some([Some(0.5_f32), None, None]));
        assert_eq!(eval_vad(&one), Some([0.5_f32, 0.0_f32, 0.0_f32]));

        let two = make_test_eval("m", &[("valence", Some(0.0)), ("dominance", Some(-0.4))]);
        assert_eq!(
            eval_vad_partial(&two),
            Some([Some(0.0_f32), None, Some(-0.4_f32)])
        );
        assert_eq!(eval_vad(&two), Some([0.0_f32, 0.0_f32, -0.4_f32]));
    }
}
