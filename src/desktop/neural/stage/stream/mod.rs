//! Always-Live Real-Time Streaming & Visual Delta Dock (`stage-live-dock`) plus
//! real-time neural cadence instruments. Every waveform bar, throughput readout,
//! phase indicator, streaming token, VAD weather micro-gauge, inner-stance quote,
//! and visual file delta preview is driven strictly from live runtime telemetry
//! in `StageModel`, `FileRevisionLedger`, and `DeltaService`.
//! Stays at 0.0 Hz when no persona is live or settling from an active stream.

mod dock;
mod flow_dock;
mod mind_card;
mod prose;

pub(crate) use dock::{paint_hscroll_overflow_controls, show_live_dock, HScrollOverflowSpec};
#[allow(unused_imports)]
pub(in crate::desktop::neural::stage) use mind_card::{
    format_workcell_hover_tooltip, paint_contemplating_live_well, paint_dual_channel_live_well,
    LiveChannelKind,
};
#[allow(unused_imports)]
pub(in crate::desktop::neural::stage) use prose::{
    inline_markdown_galley, sanitize_live_voice_prose, ProseBaseStyle,
};
#[allow(unused_imports)]
pub(crate) use prose::{
    paint_cadence_wave, paint_live_snippet_line, paint_micro_cadence_spark, paint_phase_stepper,
    paint_streaming_draft_well, paint_tool_trail,
};

#[allow(clippy::too_many_arguments, dead_code)]
pub(crate) fn paint_cadence_wave_bars_only(
    ui: &mut Ui,
    trace: Option<&PersonaStreamTrace>,
    person: &PersonaNow,
    hue: Color32,
    time: f64,
    width: f32,
    height: f32,
    p: theme::Palette,
    dark: bool,
) {
    prose::paint_cadence_wave_bars_only(ui, trace, person, hue, time, width, height, p, dark);
}

use self::dock::LatestChangeSourceTag;
use super::super::{widgets, TEAL};
use super::{
    model::{clip, NowState, PersonaNow, StageModel},
    View,
};
use crate::desktop::{
    delta::{self, ChangeKind, DeltaResult, FileRevision, FileRevisionLedger},
    design, fmt,
    flow::{FlowRelay, FlowRelayKind},
    theme,
};
use eframe::egui::{
    self, pos2, vec2, Color32, CornerRadius, CursorIcon, RichText, Sense, Stroke, StrokeKind,
    TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

const CORAL: Color32 = Color32::from_rgb(237, 133, 130);

const INDIGO_AGREEMENT: Color32 = Color32::from_rgb(142, 152, 232);

pub(crate) const WAVE_SAMPLES: usize = 28;

/// Uniform fixed-width sparkline & sliding-window ring-bucket width (`0.25s`).
const SAMPLE_BUCKET_SECS: f64 = 0.25_f64;

/// Number of `0.25s` buckets in the sliding throughput window (`8 * 0.25s = 2.0s`).
const WINDOW_BUCKETS: usize = 8;

/// Full sliding-window span (`2.0s`): velocity decays smoothly to `0.0`
/// only after `>= 2.0s` without new bytes.
const WINDOW_SECS: f64 = WINDOW_BUCKETS as f64 * SAMPLE_BUCKET_SECS;

/// Post-completion settling window so finished calls scroll off smoothly before
/// dropping back to strict `0.0 Hz` idle.
const DECAY_WINDOW_SECS: f64 = 2.0_f64;

/// Discrete real-time execution phase for an active DecisionV5 persona turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MindPhase {
    Deciding,
    Composing,
    Acting,
}

impl MindPhase {
    const ALL: [Self; 3] = [Self::Deciding, Self::Composing, Self::Acting];

    /// Derive the active phase strictly from real runtime fields on `PersonaNow`.
    pub(crate) fn from_persona(person: &PersonaNow) -> Option<Self> {
        if person.state == NowState::Acting
            || (person.state.is_live()
                && (person.call_stage == "tool" || person.tool.is_some()))
        {
            Some(Self::Acting)
        } else if person.state == NowState::Thinking {
            let has_outward = person
                .live_reply
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || person
                    .live_peer_text
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                || person.live_kind == Some(ai_personas::neural::live::LivePreviewKind::PeerMessage)
                || matches!(
                    person.active_phase_detail.as_deref(),
                    Some("Streaming response" | "Composing" | "To Peer")
                );
            if has_outward
                || (person.live_draft.is_some()
                    && person.live_reasoning.is_none()
                    && person.active_phase_detail.is_none())
            {
                Some(Self::Composing)
            } else {
                Some(Self::Deciding)
            }
        } else {
            None
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Deciding => "Deciding",
            Self::Composing => "Composing",
            Self::Acting => "Acting",
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::Deciding => "Decide",
            Self::Composing => "Compose",
            Self::Acting => "Act",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Deciding => 0,
            Self::Composing => 1,
            Self::Acting => 2,
        }
    }

    fn tone(self, persona_hue: Color32, _p: theme::Palette) -> Color32 {
        match self {
            Self::Deciding => persona_hue,
            Self::Composing => theme::GREEN,
            Self::Acting => TEAL,
        }
    }
}

/// Per-persona rolling fixed-width `0.25s` ring-bucket & `2.0s` sliding-window
/// estimator of real `stream_bytes` throughput.
#[derive(Clone, Debug, Default)]
pub(crate) struct PersonaStreamTrace {
    call_id: Option<String>,
    /// `ui_time` when this call was first observed live.
    first_observed_t: f64,
    /// Most recent `ui_time` when this live call still had `stream_bytes == 0`.
    last_zero_t: f64,
    /// True once at least one non-zero `stream_bytes` burst was observed for this call.
    has_received_bytes: bool,
    last_bytes: u64,
    /// Start timestamp of the currently accumulating `0.25s` bucket.
    bucket_start_t: f64,
    /// Timestamp of the previous `record_sample` tick for this call.
    last_update_t: f64,
    /// Bytes accumulated inside the currently open `0.25s` bucket.
    current_bucket_bytes: f64,
    /// Ring of completed `0.25s` byte counts covering up to `WINDOW_SECS` (`2.0s`).
    byte_buckets: VecDeque<f64>,
    last_byte_arrival_t: f64,
    last_active_t: f64,
    was_live: bool,
    /// Smoothed real bytes/sec throughput observed over the sliding window.
    pub bytes_per_sec: f32,
    samples: VecDeque<f32>,
    window_peak: f32,
}

impl PersonaStreamTrace {
    pub(crate) fn samples(&self) -> &VecDeque<f32> {
        &self.samples
    }

    pub(crate) fn window_peak(&self) -> f32 {
        self.window_peak
    }

    pub(crate) fn recently_received(&self, ui_time: f64) -> bool {
        self.recently_received_within(ui_time, WINDOW_SECS)
    }

    pub(crate) fn recently_received_within(&self, ui_time: f64, secs: f64) -> bool {
        self.last_byte_arrival_t > 0.0_f64
            && ui_time >= self.last_byte_arrival_t
            && (ui_time - self.last_byte_arrival_t) < secs
    }

    fn push_sample(&mut self, value: f32) {
        let clamped = if value.is_finite() && value > 0.0_f32 {
            value
        } else {
            0.0_f32
        };
        if self.samples.len() >= WAVE_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(clamped);
        self.window_peak = self
            .samples
            .iter()
            .copied()
            .fold(0.0_f32, f32::max);
    }

    fn reset_for_call(
        &mut self,
        call_id: Option<String>,
        ui_time: f64,
        is_live: bool,
        initial_bytes: u64,
    ) {
        self.call_id = call_id;
        self.first_observed_t = ui_time;
        self.last_zero_t = if initial_bytes == 0 { ui_time } else { 0.0_f64 };
        self.has_received_bytes = false;
        self.last_bytes = 0;
        self.bucket_start_t = ui_time;
        self.last_update_t = ui_time;
        self.current_bucket_bytes = 0.0_f64;
        self.byte_buckets.clear();
        self.last_byte_arrival_t = 0.0_f64;
        self.bytes_per_sec = 0.0_f32;
        if is_live {
            self.last_active_t = ui_time;
        }
    }

    fn window_rate_from_closed(&self) -> f32 {
        let n = self.byte_buckets.len();
        if n == 0 {
            return 0.0_f32;
        }
        let sum: f64 = self.byte_buckets.iter().copied().sum();
        if !sum.is_finite() || sum <= 0.0_f64 {
            return 0.0_f32;
        }
        let rate = (sum / (n as f64 * SAMPLE_BUCKET_SECS)) as f32;
        if rate.is_finite() && rate >= 1.0_f32 {
            rate
        } else {
            0.0_f32
        }
    }

    fn close_bucket(&mut self, bytes: f64) {
        let clamped = if bytes.is_finite() && bytes > 0.0_f64 {
            bytes
        } else {
            0.0_f64
        };
        if self.byte_buckets.len() >= WINDOW_BUCKETS {
            self.byte_buckets.pop_front();
        }
        self.byte_buckets.push_back(clamped);
        let rate = self.window_rate_from_closed();
        self.push_sample(rate);
    }

    fn compute_window_rate(&self, ui_time: f64) -> f32 {
        if !self.has_received_bytes {
            return 0.0_f32;
        }
        if self.last_byte_arrival_t > 0.0_f64
            && (ui_time - self.last_byte_arrival_t) >= WINDOW_SECS
        {
            return 0.0_f32;
        }
        let partial = (ui_time - self.bucket_start_t).clamp(0.0_f64, SAMPLE_BUCKET_SECS);
        let n = self.byte_buckets.len();
        if n == 0 {
            return if self.current_bucket_bytes > 0.0_f64 {
                let r = (self.current_bucket_bytes / partial.max(SAMPLE_BUCKET_SECS)) as f32;
                if r.is_finite() && r >= 1.0_f32 {
                    r
                } else {
                    0.0_f32
                }
            } else {
                0.0_f32
            };
        }
        let (window_bytes, window_secs) = if n >= WINDOW_BUCKETS {
            let oldest_keep = (1.0_f64 - partial / SAMPLE_BUCKET_SECS).clamp(0.0_f64, 1.0_f64);
            let oldest = self.byte_buckets.front().copied().unwrap_or(0.0_f64);
            let rest: f64 = self.byte_buckets.iter().skip(1).copied().sum();
            (
                oldest * oldest_keep + rest + self.current_bucket_bytes,
                WINDOW_SECS,
            )
        } else {
            let completed_sum: f64 = self.byte_buckets.iter().copied().sum();
            (
                completed_sum + self.current_bucket_bytes,
                (n as f64) * SAMPLE_BUCKET_SECS + partial,
            )
        };
        if window_secs <= 0.0_f64 || !window_bytes.is_finite() {
            return 0.0_f32;
        }
        let rate = (window_bytes / window_secs) as f32;
        if rate.is_finite() && rate >= 1.0_f32 {
            rate
        } else {
            0.0_f32
        }
    }

    fn seed_first_burst(&mut self, bytes: u64, call_started_at: Option<i64>, ui_time: f64) {
        let first_dt = if self.last_zero_t > 0.0_f64 && ui_time >= self.last_zero_t {
            let since_zero = ui_time - self.last_zero_t;
            let call_open = (ui_time - self.first_observed_t).max(0.0_f64);
            let floor = if call_open >= 0.5_f64 {
                0.5_f64
            } else {
                call_open.max(SAMPLE_BUCKET_SECS)
            };
            since_zero.clamp(floor, WINDOW_SECS)
        } else if let Some(started) = call_started_at.filter(|&ts| ts > 0) {
            let now_unix = current_unix_secs();
            let wall_elapsed = if now_unix > started {
                (now_unix - started) as f64
            } else {
                0.5_f64
            };
            wall_elapsed.clamp(0.5_f64, WINDOW_SECS)
        } else {
            0.5_f64
        };

        let n_buckets =
            ((first_dt / SAMPLE_BUCKET_SECS).round() as usize).clamp(1, WINDOW_BUCKETS);
        let per_bucket = (bytes as f64) / (n_buckets as f64);
        self.byte_buckets.clear();
        for _ in 0..n_buckets {
            self.byte_buckets.push_back(per_bucket);
        }
        self.current_bucket_bytes = 0.0_f64;
        self.bucket_start_t = ui_time;
        self.last_update_t = ui_time;
        self.last_bytes = bytes;
        self.last_byte_arrival_t = ui_time;
        self.has_received_bytes = true;

        let rate = self.window_rate_from_closed();
        self.bytes_per_sec = rate;
        self.push_sample(rate);
    }

    fn advance_streaming(&mut self, bytes: u64, ui_time: f64) {
        let delta = bytes.saturating_sub(self.last_bytes) as f64;
        if bytes > self.last_bytes {
            self.last_bytes = bytes;
            self.last_byte_arrival_t = ui_time;
        }
        if self.bucket_start_t <= 0.0_f64 || ui_time < self.bucket_start_t {
            self.bucket_start_t = ui_time;
            self.last_update_t = ui_time;
        }

        let elapsed = (ui_time - self.bucket_start_t).max(0.0_f64);
        if elapsed < SAMPLE_BUCKET_SECS {
            self.current_bucket_bytes += delta;
            self.last_update_t = ui_time.max(self.last_update_t);
            self.bytes_per_sec = self.compute_window_rate(ui_time);
            return;
        }

        let full_buckets = (elapsed / SAMPLE_BUCKET_SECS).floor() as usize;
        if full_buckets > WAVE_SAMPLES {
            self.byte_buckets.clear();
            self.current_bucket_bytes = 0.0_f64;
            for _ in 0..WAVE_SAMPLES {
                self.push_sample(0.0_f32);
            }
            self.bucket_start_t = ui_time;
            self.last_update_t = ui_time;
            if delta > 0.0_f64 {
                let per_bucket = delta / (WINDOW_BUCKETS as f64);
                for _ in 0..WINDOW_BUCKETS {
                    self.byte_buckets.push_back(per_bucket);
                }
                let rate = self.window_rate_from_closed();
                self.bytes_per_sec = rate;
                self.push_sample(rate);
            } else {
                self.bytes_per_sec = 0.0_f32;
            }
            return;
        }

        let prev_t = self.last_update_t.clamp(self.bucket_start_t, ui_time);
        let step_dt = (ui_time - prev_t).max(1e-6_f64);
        let new_bucket_start = self.bucket_start_t + (full_buckets as f64) * SAMPLE_BUCKET_SECS;

        let first_end = self.bucket_start_t + SAMPLE_BUCKET_SECS;
        let ov0 = (first_end - prev_t).clamp(0.0_f64, step_dt);
        let first_bytes = self.current_bucket_bytes + delta * (ov0 / step_dt);
        self.close_bucket(first_bytes);

        if full_buckets > 1 {
            let mid_bytes = delta * (SAMPLE_BUCKET_SECS / step_dt);
            for _ in 1..full_buckets {
                self.close_bucket(mid_bytes);
            }
        }

        let rem = (ui_time - new_bucket_start).clamp(0.0_f64, step_dt);
        self.current_bucket_bytes = if delta > 0.0_f64 {
            delta * (rem / step_dt)
        } else {
            0.0_f64
        };
        self.bucket_start_t = new_bucket_start;
        self.last_update_t = ui_time;
        self.bytes_per_sec = self.compute_window_rate(ui_time);
    }

    fn advance_idle_zeros(&mut self, ui_time: f64) {
        if self.window_peak <= 0.5_f32 {
            self.bucket_start_t = ui_time;
            self.last_update_t = ui_time;
            return;
        }
        if self.bucket_start_t <= 0.0_f64 || ui_time < self.bucket_start_t {
            self.bucket_start_t = ui_time;
            self.last_update_t = ui_time;
            return;
        }
        let elapsed = ui_time - self.bucket_start_t;
        if elapsed >= SAMPLE_BUCKET_SECS {
            let steps = ((elapsed / SAMPLE_BUCKET_SECS).floor() as usize).min(WAVE_SAMPLES);
            for _ in 0..steps {
                self.push_sample(0.0_f32);
            }
            self.bucket_start_t = if steps >= WAVE_SAMPLES {
                ui_time
            } else {
                self.bucket_start_t + (steps as f64) * SAMPLE_BUCKET_SECS
            };
            self.last_update_t = ui_time;
        }
    }
}

/// Active view tab inside the Always-Live Bottom Dock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DockMode {
    #[default]
    LiveAndChanges,
    FlowAndOutputs,
    DeltaSequence,
    RawLog,
}

/// User-selectable compact strip mode when a Mind Card has both a recent
/// command output and a recent visual file change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CardStripKind {
    Command,
    Delta,
}

/// Primary category filter inside the `Flow & Outputs` tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FlowKindFilter {
    #[default]
    All,
    Dialogue,
    Invites,
    CraftAndOps,
    Deliveries,
    Compass,
}

impl FlowKindFilter {
    const ALL: [Self; 6] = [
        Self::All,
        Self::Dialogue,
        Self::Invites,
        Self::CraftAndOps,
        Self::Deliveries,
        Self::Compass,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Dialogue => "Dialogue",
            Self::Invites => "Invites",
            Self::CraftAndOps => "Craft & Ops",
            Self::Deliveries => "Deliveries",
            Self::Compass => "Compass",
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Dialogue => "Talk",
            Self::Invites => "Invites",
            Self::CraftAndOps => "Craft",
            Self::Deliveries => "Deliv",
            Self::Compass => "Compass",
        }
    }

    fn matches(self, relay: &FlowRelay) -> bool {
        match self {
            Self::All => true,
            Self::Dialogue => {
                relay.kind == FlowRelayKind::Message
                    || relay.response.as_ref().is_some_and(|r| {
                        r.reply
                            .as_deref()
                            .is_some_and(|txt| !txt.trim().is_empty())
                    })
            }
            Self::Invites => matches!(relay.kind, FlowRelayKind::Handoff | FlowRelayKind::Agreement),
            Self::CraftAndOps => {
                matches!(relay.kind, FlowRelayKind::Command | FlowRelayKind::FileHandoff)
            }
            Self::Deliveries => {
                matches!(relay.kind, FlowRelayKind::Delivery | FlowRelayKind::Review)
            }
            Self::Compass => {
                relay.kind == FlowRelayKind::Agreement
                    || relay.response.as_ref().is_some_and(|r| {
                        r.appraisal_choice
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                            || r.maintenance_summary
                                .as_deref()
                                .is_some_and(|s| !s.trim().is_empty())
                            || r.next_model_summary
                                .as_deref()
                                .is_some_and(|s| !s.trim().is_empty())
                            || r.stance_effect
                                .as_deref()
                                .is_some_and(|s| !s.trim().is_empty())
                    })
            }
        }
    }
}

/// Terminal stream display filter in the Expanded Command Output Inspector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CommandStreamTab {
    #[default]
    Combined,
    Stdout,
    Stderr,
}

/// Vertical sizing posture for the Always-Live Bottom Dock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DockSize {
    Ticker,
    #[default]
    Docked,
    Expanded,
}

/// Output intents emitted by `show_live_dock` for Stage Canvas coordination.
#[derive(Default)]
pub(crate) struct DockOutput {
    /// Revision id to open/expand in-place on the Stage Canvas.
    pub open_delta_on_stage: Option<u64>,
    /// Revision id selected inside the dock.
    pub select_revision: Option<u64>,
}

struct FlowCountsCache {
    flow_gen: u64,
    records_gen: u64,
    scope_work: Option<String>,
    items: Arc<Vec<(String, String, usize)>>,
}

struct FlowRelaysCache {
    flow_gen: u64,
    scope_work: Option<String>,
    persona_filter: Option<String>,
    kind_filter: FlowKindFilter,
    indices: Arc<Vec<usize>>,
}

#[derive(Clone, Copy)]
struct CachedLatestChangeEntry {
    rev_id: u64,
    paired_rev_id: Option<u64>,
    source_tag: LatestChangeSourceTag,
}

struct LatestChangesCache {
    ledger_gen: u64,
    revisions_len: usize,
    scope_work: Option<String>,
    entries: Vec<CachedLatestChangeEntry>,
    merged_pairs: usize,
    all_changes_noop: bool,
}

#[derive(Clone)]
pub(super) struct DeltaBinStat {
    pub start: usize,
    pub count: usize,
    pub created: usize,
    pub modified: usize,
    pub retired: usize,
    pub magnitude: f32,
    pub rep_disp_idx: usize,
    pub rep_step_no: usize,
    pub rep_rev_id: u64,
}

pub(super) struct DeltaDensityCache {
    pub ledger_gen: u64,
    pub revisions_len: usize,
    pub scope_work: Option<String>,
    pub persona_filter: Option<String>,
    pub newest_first: bool,
    pub bins: Vec<DeltaBinStat>,
    pub max_magnitude: f32,
    pub min_magnitude: f32,
}

#[derive(Clone)]
pub(super) enum CachedTermRow {
    Section {
        label: String,
        is_stderr: bool,
    },
    Line {
        line_no: usize,
        start: usize,
        end: usize,
        is_stderr: bool,
    },
}

pub(super) struct TermRowsCache {
    pub cmd_id: u64,
    pub stream_tab: CommandStreamTab,
    pub is_hydrated: bool,
    pub stdout_len: usize,
    pub stderr_len: usize,
    pub stderr_total: u64,
    pub stdout_sig: u64,
    pub stderr_sig: u64,
    pub rows: Vec<CachedTermRow>,
}

/// Persistent Stage state for the Always-Live Real-Time Streaming & Visual Delta Dock.
pub(crate) struct StreamMonitorState {
    /// Optionally restrict the Live Minds gallery to actively working personas.
    pub(crate) filter_live_only: bool,
    /// Active dock tab (`LiveAndChanges`, `FlowAndOutputs`, `DeltaSequence`, `RawLog`).
    pub(crate) mode: DockMode,
    /// Active dock size (`Ticker`, `Docked`, `Expanded`). Defaults to `Docked`.
    pub(crate) size: DockSize,
    /// Optional persona filter in `DeltaSequence` and `FlowAndOutputs` modes.
    pub(crate) persona_filter: Option<String>,
    /// Interactive visual delta inspector state used in Expanded `DeltaSequence`.
    pub(crate) inspector: delta::ui::DeltaInspectorState,
    /// Currently selected flow relay id inside `FlowAndOutputs`.
    pub(crate) selected_flow_id: Option<u64>,
    /// Follow the newest relay automatically in `FlowAndOutputs`.
    flow_follow_live: bool,
    /// Active category filter in `FlowAndOutputs`.
    flow_kind_filter: FlowKindFilter,
    /// Ordering in `FlowAndOutputs` (`false` = chronological left-to-right baton chain).
    flow_newest_first: bool,
    /// Active stream selector inside the Expanded Command Output Inspector.
    cmd_stream_tab: CommandStreamTab,
    /// Last relay id auto-scrolled to (ensures one-shot scroll & strict 0.0 Hz idle).
    last_scrolled_flow_id: Option<u64>,
    /// Last posture used for `FlowAndOutputs` scroll tracking.
    last_flow_expanded: bool,
    /// Per-persona choice between Command Strip and Visual Delta Strip in compact Mind Cards.
    pub(super) card_strip_pref: BTreeMap<String, CardStripKind>,
    /// Display order in `DeltaSequence` (`true` = newest-first, `false` = chronological).
    delta_newest_first: bool,
    /// Internal fallback revision selection when caller passes `None`.
    selected_delta_rev: Option<u64>,
    /// One-shot scroll target inside `DeltaSequence` filmstrip (triggered by density rail or Prev/Next).
    pub(super) pending_delta_scroll_rev: Option<u64>,
    last_records_generation: u64,
    personas: BTreeMap<String, PersonaStreamTrace>,
    flow_counts_cache: Option<FlowCountsCache>,
    flow_relays_cache: Option<FlowRelaysCache>,
    latest_changes_cache: Option<LatestChangesCache>,
    pub(super) delta_density_cache: Option<DeltaDensityCache>,
    pub(super) term_rows_cache: Option<TermRowsCache>,
}

impl Default for StreamMonitorState {
    fn default() -> Self {
        Self {
            filter_live_only: false,
            mode: DockMode::LiveAndChanges,
            size: DockSize::Docked,
            persona_filter: None,
            inspector: delta::ui::DeltaInspectorState::default(),
            selected_flow_id: None,
            flow_follow_live: true,
            flow_kind_filter: FlowKindFilter::All,
            flow_newest_first: false,
            cmd_stream_tab: CommandStreamTab::Combined,
            last_scrolled_flow_id: None,
            last_flow_expanded: false,
            card_strip_pref: BTreeMap::new(),
            delta_newest_first: true,
            selected_delta_rev: None,
            pending_delta_scroll_rev: None,
            last_records_generation: 0,
            personas: BTreeMap::new(),
            flow_counts_cache: None,
            flow_relays_cache: None,
            latest_changes_cache: None,
            delta_density_cache: None,
            term_rows_cache: None,
        }
    }
}

impl StreamMonitorState {
    /// Transition dock size (`Ticker`, `Docked`, or `Expanded`).
    pub(crate) fn set_size(&mut self, size: DockSize) {
        self.size = size;
    }

    /// Select a specific flow relay inside `FlowAndOutputs`, optionally expanding in-place.
    pub(crate) fn select_flow_relay(&mut self, relay_id: u64, expand: bool) {
        self.mode = DockMode::FlowAndOutputs;
        self.selected_flow_id = Some(relay_id);
        self.flow_follow_live = false;
        self.flow_kind_filter = FlowKindFilter::All;
        self.persona_filter = None;
        self.last_scrolled_flow_id = None;
        if expand {
            self.set_size(DockSize::Expanded);
        } else if self.size == DockSize::Ticker {
            self.set_size(DockSize::Docked);
        }
    }

    /// Sample real `stream_bytes` progression for every persona in `model`.
    /// Performs zero work on completely static idle workspaces.
    pub(crate) fn record_sample(&mut self, model: &StageModel, ui_time: f64) {
        if !ui_time.is_finite() || ui_time < 0.0_f64 {
            return;
        }
        let gen_changed = model.records_generation != self.last_records_generation;
        let any_live = model.personas.iter().any(|p| p.state.is_live());
        let any_decaying = self.personas.values().any(|t| {
            t.was_live
                || (t.window_peak > 0.5_f32
                    && t.last_active_t > 0.0_f64
                    && ui_time >= t.last_active_t
                    && (ui_time - t.last_active_t) < DECAY_WINDOW_SECS)
        });
        if !gen_changed && !any_live && !any_decaying {
            return;
        }

        for person in &model.personas {
            if !self.personas.contains_key(person.id.as_str()) {
                self.personas
                    .insert(person.id.clone(), PersonaStreamTrace::default());
            }
            let Some(trace) = self.personas.get_mut(person.id.as_str()) else {
                continue;
            };
            let is_live = person.state.is_live();
            if person.call_id != trace.call_id {
                trace.reset_for_call(
                    person.call_id.clone(),
                    ui_time,
                    is_live,
                    person.stream_bytes,
                );
            }

            if is_live {
                trace.was_live = true;
                trace.last_active_t = ui_time;
                if person.stream_bytes < trace.last_bytes {
                    trace.reset_for_call(
                        person.call_id.clone(),
                        ui_time,
                        true,
                        person.stream_bytes,
                    );
                }
                if !trace.has_received_bytes {
                    if person.stream_bytes > 0 {
                        trace.seed_first_burst(
                            person.stream_bytes,
                            person.call_started_at,
                            ui_time,
                        );
                    } else {
                        trace.last_zero_t = ui_time;
                        trace.advance_idle_zeros(ui_time);
                        trace.bytes_per_sec = 0.0_f32;
                    }
                } else {
                    trace.advance_streaming(person.stream_bytes, ui_time);
                }
            } else {
                if trace.was_live {
                    trace.was_live = false;
                    trace.last_active_t = ui_time;
                    trace.bytes_per_sec = 0.0_f32;
                    trace.byte_buckets.clear();
                    trace.current_bucket_bytes = 0.0_f64;
                    trace.has_received_bytes = false;
                    trace.bucket_start_t = ui_time;
                    trace.last_update_t = ui_time;
                    trace.push_sample(0.0_f32);
                } else if trace.last_active_t > 0.0_f64
                    && ui_time >= trace.last_active_t
                    && (ui_time - trace.last_active_t) < DECAY_WINDOW_SECS
                {
                    trace.advance_idle_zeros(ui_time);
                }
                trace.bytes_per_sec = 0.0_f32;
            }
        }

        if gen_changed {
            let valid: BTreeSet<&str> = model.personas.iter().map(|p| p.id.as_str()).collect();
            self.personas.retain(|id, _| valid.contains(id.as_str()));
            self.last_records_generation = model.records_generation;
        }
    }

    /// True ONLY while a visible high-frequency stream animation (active streaming
    /// draft/bytes or decaying real waveform bars) is on screen. Awaiting TTFT/tool
    /// ticks calmly at 1 Hz instead of burning 30 Hz, and static idle stays at 0.0 Hz.
    pub(crate) fn is_animating(&self, model: &StageModel, ui_time: f64) -> bool {
        let dock_hides_live_views = self.size == DockSize::Expanded
            && matches!(
                self.mode,
                DockMode::DeltaSequence | DockMode::FlowAndOutputs | DockMode::RawLog
            );
        if dock_hides_live_views {
            return false;
        }
        const DRAFT_ANIMATION_STALL_SECS: f64 = 3.0_f64;
        let any_streaming = model.personas.iter().any(|p| {
            if !p.state.is_live() {
                return false;
            }
            let is_workcell = p.call_stage == "workcell";
            let has_draft = !is_workcell
                && [
                    p.live_draft.as_deref(),
                    p.live_reasoning.as_deref(),
                    p.live_peer_text.as_deref(),
                    p.live_reply.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|s| !s.trim().is_empty());
            let trace = self.personas.get(p.id.as_str());
            let recent_bytes = trace.is_some_and(|t| t.recently_received(ui_time));
            let recent_draft_bytes =
                trace.is_some_and(|t| t.recently_received_within(ui_time, DRAFT_ANIMATION_STALL_SECS));
            recent_bytes || (has_draft && recent_draft_bytes)
        });
        if any_streaming {
            return true;
        }
        self.personas.values().any(|t| {
            !t.was_live
                && t.window_peak > 0.5_f32
                && t.last_active_t > 0.0_f64
                && ui_time >= t.last_active_t
                && (ui_time - t.last_active_t) < DECAY_WINDOW_SECS
        })
    }

    pub(crate) fn trace(&self, id: &str) -> Option<&PersonaStreamTrace> {
        self.personas.get(id)
    }

    pub(crate) fn total_bytes_per_sec(&self, model: &StageModel) -> f32 {
        model
            .personas
            .iter()
            .filter(|p| p.state.is_live())
            .filter_map(|p| self.personas.get(&p.id))
            .map(|t| t.bytes_per_sec)
            .sum()
    }

    pub(crate) fn live_count(model: &StageModel) -> usize {
        model.personas.iter().filter(|p| p.state.is_live()).count()
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    fmt::format_bytes(bytes)
}

pub(crate) fn format_rate(bps: f32) -> String {
    if !bps.is_finite() || bps < 1.0_f32 {
        "0 B/s".to_owned()
    } else if bps >= 1024.0_f32 {
        format!("{:.1} KB/s", bps / 1024.0_f32)
    } else {
        format!("{:.0} B/s", bps)
    }
}

thread_local! {
    static FRAME_UNIX_SECS: Cell<(u64, i64)> = const { Cell::new((u64::MAX, 0)) };
}

pub(crate) fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Hoist `SystemTime::now()` once per egui frame so repeated elapsed/relative
/// timestamp formatters across cards and rows never make per-widget syscalls.
pub(crate) fn frame_unix_secs(ctx: &egui::Context) -> i64 {
    let frame = ctx.cumulative_frame_nr();
    FRAME_UNIX_SECS.with(|cell| {
        let (cached_frame, cached_secs) = cell.get();
        if cached_frame == frame && cached_secs > 0 {
            return cached_secs;
        }
        let now = current_unix_secs();
        cell.set((frame, now));
        now
    })
}

pub(crate) fn format_elapsed_at(started_at: Option<i64>, now_unix: i64) -> Option<String> {
    let start = started_at.filter(|&ts| ts > 0)?;
    if now_unix <= 0 {
        return None;
    }
    let secs = (now_unix - start).max(0);
    if secs >= 3600 {
        Some(format!(
            "{}:{:02}:{:02}",
            secs / 3600,
            (secs % 3600) / 60,
            secs % 60
        ))
    } else {
        Some(format!("{:02}:{:02}", secs / 60, secs % 60))
    }
}

pub(crate) fn format_elapsed(started_at: Option<i64>) -> Option<String> {
    format_elapsed_at(started_at, current_unix_secs())
}

pub(super) fn is_visual_delta(delta: Option<&DeltaResult>) -> bool {
    crate::desktop::delta::ui::is_visual_delta(delta)
}

pub(super) fn short_format_badge(path: &str) -> (String, Color32) {
    let (pill_tag, pill_tone) = widgets::format_pill(path);
    let leaf = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let ext = Path::new(leaf)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .unwrap_or("");
    if !ext.is_empty() {
        let lower = ext.to_ascii_lowercase();
        let short = match lower.as_str() {
            "markdown" | "mdown" | "mkd" | "mdx" => Some("MD".to_owned()),
            "yaml" => Some("YML".to_owned()),
            "kicad_pcb" => Some("PCB".to_owned()),
            "kicad_sch" => Some("SCH".to_owned()),
            "kicad_pro" => Some("PRO".to_owned()),
            "jsonl" | "ndjson" => Some("JSONL".to_owned()),
            other if (1..=4).contains(&other.len()) && other.bytes().all(|b| b.is_ascii_alphanumeric()) => {
                Some(other.to_ascii_uppercase())
            }
            _ => None,
        };
        if let Some(tag) = short {
            return (tag, pill_tone);
        }
    }
    (pill_tag.to_owned(), pill_tone)
}

pub(crate) fn throughput_summary(
    person: &PersonaNow,
    trace: Option<&PersonaStreamTrace>,
) -> Option<String> {
    let bps = trace.map_or(0.0_f32, |t| t.bytes_per_sec);
    if person.stream_bytes > 0 && bps >= 1.0_f32 {
        Some(format!(
            "{} · {}",
            format_bytes(person.stream_bytes),
            format_rate(bps)
        ))
    } else if person.stream_bytes > 0 {
        Some(format_bytes(person.stream_bytes))
    } else {
        None
    }
}

pub(crate) fn phosphor_caret_color(hue: Color32, time: f64, p: theme::Palette) -> Color32 {
    let breath = 0.35_f32 + 0.65_f32 * (((time * 4.6_f64).sin() as f32) * 0.5_f32 + 0.5_f32);
    p.ink(hue).gamma_multiply(breath)
}

fn scoped_revision_count(view: &View, ledger: &FileRevisionLedger) -> usize {
    match view.scope_work {
        Some(wid) => ledger.work_revision_count(wid),
        None => ledger.revisions.len(),
    }
}

fn scoped_flow_count(view: &View) -> usize {
    match view.scope_work {
        Some(wid) => view.flow.work_relay_indices(wid).len(),
        None => view.flow.relays.len(),
    }
}

fn short_target_leaf(target: &str) -> &str {
    fmt::short_path_leaf(target)
}

/// Map internal RPC tool names (e.g. `asset.save`, `result.deliver`, `peer.respond`)
/// into crisp past-tense human studio craft verbs for Mind Card tool trails.
pub(in crate::desktop::neural::stage) fn human_tool_verb(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed {
        "asset.save" => "Saved file".to_owned(),
        "asset.read" => "Read file".to_owned(),
        "asset.list" => "Listed files".to_owned(),
        "asset.delete" | "asset.retire" => "Retired file".to_owned(),
        "result.deliver" => "Delivered".to_owned(),
        "result.review" => "Reviewed".to_owned(),
        "result.verify" | "result.check" => "Checked".to_owned(),
        "peer.message" => "Messaged peer".to_owned(),
        "peer.respond" => "Replied to peer".to_owned(),
        "peer.invite" => "Invited peer".to_owned(),
        "persona.initialize" => "Forged E1".to_owned(),
        "persona.maintain" | "persona.update" => "Tuned compass".to_owned(),
        "workspace.write" | "file.write" => "Wrote file".to_owned(),
        "workspace.read" | "file.read" => "Read file".to_owned(),
        "workspace.edit" | "file.edit" => "Edited file".to_owned(),
        "workspace.list" | "file.list" => "Listed workspace".to_owned(),
        "command.run" | "shell.run" | "exec" => "Ran command".to_owned(),
        "agreement.propose" => "Proposed compact".to_owned(),
        "agreement.respond" => "Answered compact".to_owned(),
        "outcome.create" | "outcome.update" => "Updated outcome".to_owned(),
        "workcell.dispatch" => "Delegated".to_owned(),
        "workcell.answer_consultation" => "Answered workcell".to_owned(),
        "workcell.cancel" => "Cancelled workcell".to_owned(),
        "workcell.status" => "Checked workcells".to_owned(),
        other => {
            if let Some((_, tail)) = other.rsplit_once('.') {
                let words = tail.replace('_', " ");
                let mut chars = words.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => other.to_owned(),
                }
            } else {
                other.to_owned()
            }
        }
    }
}

/// Active present-participle studio verb for an in-flight tool call.
pub(super) fn human_tool_verb_active(raw: &str, queued: bool) -> String {
    let trimmed = raw.trim();
    if queued {
        return format!("Queued {}", human_tool_verb(trimmed).to_ascii_lowercase());
    }
    match trimmed {
        "asset.save" => "Saving file".to_owned(),
        "asset.read" => "Reading file".to_owned(),
        "asset.list" => "Listing files".to_owned(),
        "result.deliver" => "Delivering".to_owned(),
        "result.review" => "Reviewing".to_owned(),
        "result.verify" | "result.check" => "Checking".to_owned(),
        "peer.message" => "Messaging peer".to_owned(),
        "peer.respond" => "Replying to peer".to_owned(),
        "peer.invite" => "Inviting peer".to_owned(),
        "persona.initialize" => "Forging E1".to_owned(),
        "persona.maintain" | "persona.update" => "Tuning compass".to_owned(),
        "workspace.write" | "file.write" => "Writing file".to_owned(),
        "workspace.read" | "file.read" => "Reading file".to_owned(),
        "workspace.edit" | "file.edit" => "Editing file".to_owned(),
        "command.run" | "shell.run" | "exec" => "Running command".to_owned(),
        "agreement.propose" => "Proposing compact".to_owned(),
        "agreement.respond" => "Answering compact".to_owned(),
        "outcome.create" | "outcome.update" => "Updating outcome".to_owned(),
        "workcell.dispatch" => "Delegating".to_owned(),
        "workcell.answer_consultation" => "Answering workcell".to_owned(),
        "workcell.cancel" => "Cancelling workcell".to_owned(),
        "workcell.status" => "Checking workcells".to_owned(),
        other => format!("Running {}", human_tool_verb(other)),
    }
}

/// Word-boundary string clipping that never slices mid-word (`Data integrit...`, `Git-ba...`).
pub(super) fn clip_words(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let max_chars = max_chars.max(8);
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let budget = max_chars.saturating_sub(1);
    let mut byte_end = trimmed.len();
    for (idx, (bi, _)) in trimmed.char_indices().enumerate() {
        if idx == budget {
            byte_end = bi;
            break;
        }
    }
    let slice = &trimmed[..byte_end];
    let clean = if let Some((head, _)) = slice.rsplit_once(char::is_whitespace) {
        let h = head.trim_end_matches([
            '…', ',', ';', ':', '.', '—', '–', '-', '(', '[', '"', '\'', ' ',
        ]);
        if !h.is_empty() && h.chars().count() >= 4 {
            h
        } else {
            slice.trim_end()
        }
    } else {
        slice.trim_end()
    };
    format!("{clean}…")
}

/// Active tool chip strictly for real in-flight tools (`person.tool.is_some()`),
/// never falling back to `active_phase_detail` (`"Streaming decision"`).
pub(in crate::desktop::neural::stage) fn format_active_tool_only_chip(
    person: &PersonaNow,
    max_total_chars: usize,
) -> Option<(String, String)> {
    let tool = person
        .tool
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())?;
    let target_raw = person
        .tool_target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let verb = human_tool_verb_active(tool, person.tool_queued);
    let (label, tip) = if let Some(tgt) = target_raw {
        let leaf = short_target_leaf(tgt);
        let combined = format!("{verb} · {leaf}");
        (
            clip_words(&combined, max_total_chars),
            format!("{verb} ({tool})\nTarget: {tgt}"),
        )
    } else {
        (
            clip_words(&verb, max_total_chars),
            format!("{verb} ({tool})"),
        )
    };
    Some((label, tip))
}

fn format_tool_activity_chip(person: &PersonaNow, max_total_chars: usize) -> Option<(String, String)> {
    if let Some(chip) = format_active_tool_only_chip(person, max_total_chars) {
        return Some(chip);
    }

    if person.state.is_live() {
        if let Some(detail) = person
            .active_phase_detail
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            return Some((clip_words(detail, max_total_chars), detail.to_owned()));
        }
    }
    None
}

fn revision_headline_text(rev: &FileRevision, delta: Option<&DeltaResult>) -> String {
    if let Some(d) = delta {
        let h = d.headline.trim();
        if !h.is_empty() {
            return h.to_owned();
        }
    }
    let desc = rev.description.trim();
    if !desc.is_empty() {
        return desc.to_owned();
    }
    match rev.change_kind {
        ChangeKind::Created => "Created file".to_owned(),
        ChangeKind::PathRecreated => "Recreated file".to_owned(),
        ChangeKind::Retired => "Retired file".to_owned(),
        ChangeKind::MetadataOnly => "Updated metadata".to_owned(),
        ChangeKind::Modified => "Updated file".to_owned(),
    }
}

pub(super) fn paint_filter_chip(
    ui: &mut Ui,
    label: &str,
    active: bool,
    tone: Color32,
    dot: Option<Color32>,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let rt = if active {
        design::semibold(label, 10.5_f32)
    } else {
        design::medium(label, 10.5_f32)
    };
    let galley = WidgetText::from(rt).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let gsz = galley.size();
    let dot_zone = if dot.is_some() { 10.0_f32 } else { 0.0_f32 };
    let pad_x = 7.0_f32;
    let w = (pad_x * 2.0_f32 + dot_zone + gsz.x).ceil();
    let h = 20.0_f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if active {
            p.panel
                .lerp_to_gamma(tone, if dark { 0.20_f32 } else { 0.12_f32 })
        } else if hovered {
            p.hover.gamma_multiply(0.75_f32)
        } else {
            Color32::TRANSPARENT
        };
        let ink = if active {
            p.ink_on(tone, fill)
        } else if hovered {
            p.text
        } else {
            p.muted
        };
        let painter = ui.painter();
        if fill != Color32::TRANSPARENT {
            painter.rect_filled(rect, CornerRadius::same(6), fill);
        }
        if active {
            painter.rect_stroke(
                rect,
                CornerRadius::same(6),
                Stroke::new(0.85_f32, p.border_for(tone)),
                StrokeKind::Inside,
            );
        }
        let cy = rect.center().y;
        let mut x = rect.left() + pad_x;
        if let Some(dot_tone) = dot {
            let dot_bg = if fill != Color32::TRANSPARENT {
                fill
            } else {
                p.panel
            };
            let dot_col = p.ink_on(dot_tone, dot_bg);
            painter.circle_filled(pos2(x + 2.5_f32, cy), 2.5_f32, dot_col);
            x += dot_zone;
        }
        painter.galley(pos2(x, cy - gsz.y * 0.5_f32), galley, ink);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

#[allow(clippy::too_many_arguments)]
fn paint_persona_filter_chips(
    ui: &mut Ui,
    view: &View,
    current_filter: Option<&str>,
    total_count: usize,
    items: &[(String, String, usize)],
    compact: bool,
    show_all_chip: bool,
    p: theme::Palette,
    dark: bool,
) -> Option<Option<String>> {
    let mut picked: Option<Option<String>> = None;
    if show_all_chip {
        let all_active = current_filter.is_none();
        let all_lbl = if compact {
            "All".to_owned()
        } else {
            format!("All ({total_count})")
        };
        if paint_filter_chip(ui, &all_lbl, all_active, p.accent, None, p, dark).clicked()
            && !all_active
        {
            picked = Some(None);
        }
    } else if !compact {
        ui.add(
            egui::Label::new(
                RichText::new("Involving:")
                    .monospace()
                    .size(9.6_f32)
                    .color(p.muted),
            )
            .extend()
            .selectable(false),
        );
    }
    let name_cap = if compact { 8 } else { 14 };
    for (pid, label, cnt) in items {
        let active = current_filter == Some(pid.as_str());
        let hue = view.color(pid);
        let chip_lbl = format!("{} ({cnt})", clip(label, name_cap));
        if paint_filter_chip(ui, &chip_lbl, active, hue, Some(hue), p, dark).clicked() {
            picked = Some(if active { None } else { Some(pid.clone()) });
        }
    }
    picked
}

fn scoped_personas<'a>(view: &View<'a>) -> Vec<&'a PersonaNow> {
    let model = view.model;
    match view.scope_work {
        Some(wid) => {
            let member_ids: BTreeSet<&str> = model
                .work(wid)
                .map(|w| w.members.iter().map(String::as_str).collect())
                .unwrap_or_default();
            let delivery_owners: BTreeSet<&str> = model
                .deliveries
                .iter()
                .filter(|d| d.work == wid)
                .map(|d| d.owner.as_str())
                .collect();
            model
                .personas
                .iter()
                .filter(|person| {
                    person.work.as_deref() == Some(wid)
                        || person.works.iter().any(|w| w == wid)
                        || member_ids.contains(person.id.as_str())
                        || delivery_owners.contains(person.id.as_str())
                })
                .map(|person| model.persona_for_scope(&person.id, Some(wid)).unwrap_or(person))
                .collect()
        }
        None => model.personas.iter().collect(),
    }
}

fn theater_pill_btn(
    ui: &mut Ui,
    label: &str,
    active: bool,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    if !ui.is_enabled() {
        let fill = if dark { p.field } else { p.header };
        let ink = p.muted_subtle();
        let stroke = Stroke::new(0.75_f32, p.border);
        let rt = RichText::new(label).monospace().size(10.0_f32).color(ink);
        return ui
            .scope(|ui| {
                if ui.is_visible() {
                    ui.set_opacity(1.0_f32);
                }
                ui.add(
                    egui::Button::new(rt)
                        .small()
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(vec2(0.0_f32, 19.0_f32))
                        .wrap_mode(TextWrapMode::Extend),
                )
            })
            .inner;
    }
    let fill = if active {
        p.panel
            .lerp_to_gamma(tone, if dark { 0.22_f32 } else { 0.13_f32 })
    } else {
        Color32::TRANSPARENT
    };
    let ink = if active {
        p.ink_on(tone, fill)
    } else {
        p.muted
    };
    let stroke = if active {
        Stroke::new(0.95_f32, p.border_for(tone))
    } else {
        Stroke::new(0.75_f32, p.hairline)
    };
    let rt = if active {
        design::mono_bold(label, 10.0_f32).color(ink)
    } else {
        RichText::new(label).monospace().size(10.0_f32).color(ink)
    };
    ui.add(
        egui::Button::new(rt)
            .small()
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(8))
            .min_size(vec2(0.0_f32, 19.0_f32))
            .wrap_mode(TextWrapMode::Extend),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
}

fn clock_hms(ts: i64) -> String {
    fmt::clock_hms(ts)
}

fn format_duration_ms(ms: u64) -> String {
    if ms == 0 {
        "<1s".to_owned()
    } else if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0_f64)
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

pub(super) fn humanize_work_status(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("ongoing") {
        "Ongoing"
    } else if trimmed.eq_ignore_ascii_case("paused") {
        "Paused"
    } else if trimmed.eq_ignore_ascii_case("partial") {
        "Partial"
    } else if trimmed.eq_ignore_ascii_case("blocked") {
        "Blocked"
    } else if trimmed.eq_ignore_ascii_case("individual_sufficient") {
        "Slice ready"
    } else if trimmed.eq_ignore_ascii_case("shared_sufficient") {
        "Shared ready"
    } else {
        trimmed
    }
}

/// Resolve the display label & tone for a persona's `work_status` badge.
/// When a persona is currently paused, canceled, uncertain, stopped, declined,
/// departed, or retired, never show a stale teal `"Ongoing"` badge from an earlier turn.
pub(super) fn resolve_work_status_chip(
    raw: &str,
    persona_state: Option<NowState>,
    p: theme::Palette,
) -> Option<(&str, Color32)> {
    let st = raw.trim();
    if st.is_empty() || st.eq_ignore_ascii_case("ongoing") {
        match persona_state {
            Some(NowState::Paused) => return Some(("Paused", p.amber)),
            Some(NowState::Canceled) => return Some(("Canceled", CORAL)),
            Some(NowState::Uncertain) => return Some(("Uncertain", CORAL)),
            Some(NowState::Stopped) => return Some(("Stopped", p.muted)),
            Some(NowState::Declined) => return Some(("Declined", p.muted)),
            Some(NowState::Departed) => return Some(("Departed", p.muted)),
            Some(NowState::Retired) => return Some(("Retired", p.muted)),
            _ => {}
        }
    }
    if st.is_empty() {
        return None;
    }
    Some((humanize_work_status(st), flow_dock::work_status_tone(st, p)))
}

fn actor_display_name(view: &View, actor: &str, is_operator: bool) -> String {
    if let Some(rest) = actor.strip_prefix("workcell:") {
        let clean = rest.trim();
        if clean.is_empty() || clean.starts_with("wc_") {
            "Workcell".to_owned()
        } else {
            ai_personas::protocol::acp::workcell_surface_label(clean, false)
        }
    } else if is_operator || actor.eq_ignore_ascii_case("user") || actor.starts_with("operator:") {
        let trimmed = actor.strip_prefix("operator:").unwrap_or(actor).trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("user") {
            "You".to_owned()
        } else {
            trimmed.to_owned()
        }
    } else if actor.is_empty() {
        "System".to_owned()
    } else {
        view.model.label(actor).to_owned()
    }
}

fn actor_tone(view: &View, actor: &str, is_operator: bool, p: theme::Palette) -> Color32 {
    if actor.starts_with("workcell:") {
        p.teal
    } else if is_operator || actor.eq_ignore_ascii_case("user") || actor.starts_with("operator:") {
        p.accent
    } else if actor.is_empty() {
        p.muted
    } else {
        view.color(actor)
    }
}

fn is_path_boundary(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | b'\'' | b'"' | b'=' | b':' | b'(' | b')' | b'[' | b']'
            | b',' | b';'
    )
}

fn replace_root_prefix(input: &str, root: &str) -> String {
    if root.is_empty() || root == "/" || !input.contains(root) {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while let Some(rel) = input[i..].find(root) {
        let start = i + rel;
        let end = start + root.len();
        let left_ok = start == 0 || is_path_boundary(bytes[start - 1]);
        let next_b = bytes.get(end).copied();
        if left_ok && matches!(next_b, Some(b'/' | b'\\')) {
            out.push_str(&input[i..start]);
            i = end + 1;
        } else if left_ok && next_b.is_none_or(is_path_boundary) {
            out.push_str(&input[i..start]);
            out.push('.');
            i = end;
        } else {
            out.push_str(&input[i..end]);
            i = end;
        }
    }
    out.push_str(&input[i..]);
    out
}

fn strip_known_workspaces_marker(input: &str, marker: &str, sep: u8) -> String {
    if !input.contains(marker) {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find(marker) {
        let m_start = cursor + rel;
        let mut tok_start = m_start;
        while tok_start > cursor && !is_path_boundary(bytes[tok_start - 1]) {
            tok_start -= 1;
        }
        let after_marker = m_start + marker.len();
        let mut slug_end = after_marker;
        while slug_end < bytes.len()
            && bytes[slug_end] != sep
            && bytes[slug_end] != b'/'
            && bytes[slug_end] != b'\\'
            && !is_path_boundary(bytes[slug_end])
        {
            slug_end += 1;
        }
        if slug_end == after_marker {
            out.push_str(&input[cursor..after_marker]);
            cursor = after_marker;
            continue;
        }
        out.push_str(&input[cursor..tok_start]);
        if bytes.get(slug_end).is_some_and(|&b| b == sep || b == b'/' || b == b'\\') {
            cursor = slug_end + 1;
        } else {
            out.push('.');
            cursor = slug_end;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

/// Strip the active workspace's absolute host directory prefix (and standard
/// `~/.local/share/ai-personas/workspaces/<slug>/` prefixes) so command previews
/// and single-line logs show short relative paths instead of host paths.
pub(crate) fn strip_workspace_prefixes(text: &str, root: &Path) -> String {
    let root_raw = root.to_string_lossy();
    let root_clean = root_raw.trim_end_matches(['/', '\\']);
    let mut out = replace_root_prefix(text, root_clean);
    if out.contains("/.local/share/ai-personas/workspaces/") {
        out = strip_known_workspaces_marker(&out, "/.local/share/ai-personas/workspaces/", b'/');
    }
    if out.contains("\\ai-personas\\workspaces\\") {
        out = strip_known_workspaces_marker(&out, "\\ai-personas\\workspaces\\", b'\\');
    }
    out
}

fn is_box_drawing_char(c: char) -> bool {
    matches!(c, '\u{2500}'..='\u{257F}' | '❱' | '▲' | '▼' | '◀' | '▶')
}

fn strip_pipe_line_gutters(s: &str) -> String {
    if !s.contains('|') {
        return s.to_owned();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'|' {
            let mut j = i + 1;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            let d_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let d_len = j - d_start;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if d_len > 0 && d_len <= 6 && bytes.get(j) == Some(&b'|') {
                out.push(' ');
                i = j + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn clean_inline_fragments(s: &str) -> String {
    let no_gutters = strip_pipe_line_gutters(s);
    let mut stripped = String::with_capacity(no_gutters.len());
    for ch in no_gutters.chars() {
        if is_box_drawing_char(ch) || matches!(ch, '\n' | '\r' | '\t') {
            stripped.push(' ');
        } else {
            stripped.push(ch);
        }
    }
    let mut out = String::with_capacity(stripped.len());
    for tok in stripped.split_whitespace() {
        let is_divider = tok.len() >= 3
            && tok
                .chars()
                .all(|c| matches!(c, '-' | '=' | '_' | '~' | '+' | '|'));
        if is_divider || tok == "|" || tok == "||" {
            continue;
        }
        let cleaned_tok = tok.trim_matches('|');
        if cleaned_tok.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(cleaned_tok);
    }
    out.trim_matches(|c: char| matches!(c, ' ' | '|' | '·' | '-'))
        .trim()
        .to_owned()
}

fn looks_like_exception_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.starts_with("File ") || t.starts_with("Traceback ") {
        return false;
    }
    let Some((head, tail)) = t.split_once(':') else {
        return false;
    };
    let head = head.trim();
    if head.is_empty() || tail.trim().is_empty() || head.contains(' ') {
        return false;
    }
    head.ends_with("Error")
        || head.ends_with("Exception")
        || head.ends_with("Warning")
        || head.ends_with("Exit")
        || head.ends_with("Interrupt")
        || head.ends_with("Failure")
}

fn sanitize_preview_body(body: &str) -> String {
    let has_box = body.chars().any(is_box_drawing_char);
    let has_closing_box = body.contains(['╰', '╯', '└', '┘']);

    // 1. If a Rich traceback box appears (complete or truncated mid-box), preserve any clean
    //    prose lead before the first box char alongside any trailing exception line after box close.
    if has_box {
        let first_box_idx = body
            .char_indices()
            .find(|&(_, c)| is_box_drawing_char(c))
            .map(|(i, _)| i);
        let lead = first_box_idx
            .map(|i| {
                clean_inline_fragments(&body[..i])
                    .trim_end_matches([':', '·', '-', '—', '–', '(', '[', ' '])
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default();
        if has_closing_box {
            if let Some((last_idx, last_ch)) = body
                .char_indices()
                .rev()
                .find(|&(_, c)| is_box_drawing_char(c))
            {
                let tail = &body[last_idx + last_ch.len_utf8()..];
                let cleaned_tail = clean_inline_fragments(tail)
                    .trim_end_matches([')', ']'])
                    .trim()
                    .to_owned();
                if cleaned_tail.chars().any(char::is_alphanumeric) {
                    if !lead.is_empty() && !lead.contains(&cleaned_tail) {
                        return format!("{lead} — {cleaned_tail}");
                    }
                    return cleaned_tail;
                }
            }
        }
        if !lead.is_empty() && lead.chars().any(char::is_alphanumeric) {
            return lead;
        }
    }

    // 2. For multi-line text, scan in reverse for an explicit `SomeError: message` exception line,
    //    or pick the cleanest non-box, non-boilerplate line.
    if body.contains('\n') {
        for raw_line in body.lines().rev() {
            let cleaned = clean_inline_fragments(raw_line);
            if looks_like_exception_line(&cleaned) {
                return cleaned;
            }
        }
        for raw_line in body.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("Traceback (most recent call last)")
                || trimmed.starts_with("File \"")
            {
                continue;
            }
            if has_box {
                let box_cnt = trimmed.chars().filter(|&c| is_box_drawing_char(c)).count();
                let total_cnt = trimmed.chars().count().max(1);
                if box_cnt * 2 >= total_cnt {
                    continue;
                }
            }
            let cleaned = clean_inline_fragments(trimmed);
            if cleaned.chars().any(char::is_alphanumeric) {
                return cleaned;
            }
        }
    }

    clean_inline_fragments(body)
}

/// Sanitize raw single-line error/log/command previews by removing ANSI escape
/// codes, Python Rich traceback box-drawing frames (`╭───`, `│ 307 │`, `└───`),
/// ASCII pipe line gutters (`| 307 |`), and multi-line noise while preserving
/// clean prefixes like `Runner failure · `.
pub(crate) fn sanitize_single_line_preview(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let stripped_owned;
    let effective = if trimmed.as_bytes().contains(&0x1b)
        || trimmed
            .bytes()
            .any(|b| (b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t')) || b == 0x7f)
    {
        stripped_owned = strip_ansi_and_control_chars(trimmed);
        stripped_owned.trim()
    } else {
        trimmed
    };
    if effective.is_empty() {
        return String::new();
    }
    let needs_clean = effective.contains(['\n', '\r', '|'])
        || effective.contains("---")
        || effective.contains("___")
        || effective.contains("===")
        || effective.chars().any(is_box_drawing_char);
    if !needs_clean {
        return effective.to_owned();
    }
    if let Some((prefix, rest)) = effective.split_once(" · ") {
        let prefix_clean = !prefix.contains(['\n', '\r', '|'])
            && !prefix.chars().any(is_box_drawing_char)
            && !prefix.trim().is_empty();
        if prefix_clean {
            let body = sanitize_preview_body(rest);
            if body.is_empty() {
                return prefix.trim().to_owned();
            }
            return format!("{} · {body}", prefix.trim());
        }
    }
    sanitize_preview_body(effective)
}

fn strip_ansi_and_control_chars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            match bytes.get(i + 1).copied() {
                // CSI sequence: ESC [ <params/intermediates> <final 0x40..=0x7E>
                Some(b'[') => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                // OSC sequence: ESC ] ... (BEL 0x07 or ST ESC \)
                Some(b']') => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                // DCS / SOS / PM / APC string sequences terminated by ST (ESC \)
                Some(b'P' | b'X' | b'^' | b'_') => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                // 3-byte charset designation sequences: ESC ( X, ESC ) X, ESC * X, ESC + X
                Some(b'(' | b')' | b'*' | b'+') => {
                    if bytes.get(i + 2).is_some_and(|&c| (0x20..=0x7E).contains(&c)) {
                        i += 3;
                    } else {
                        i += 2;
                    }
                    continue;
                }
                // Standard 2-byte ESC sequences (e.g. ESC 7, ESC 8, ESC =, ESC >, ESC c, ESC M)
                Some(next) if (0x20..=0x7E).contains(&next) => {
                    i += 2;
                    continue;
                }
                _ => {
                    i += 1;
                    continue;
                }
            }
        }
        if b == b'\r' {
            if bytes.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
            out.push('\n');
            i += 1;
            continue;
        }
        if b == b'\n' {
            out.push('\n');
            i += 1;
            continue;
        }
        if b == b'\t' {
            out.push(' ');
            i += 1;
            continue;
        }
        if b < 0x20 || b == 0x7f {
            i += 1;
            continue;
        }
        let ch = raw[i..].chars().next().unwrap_or(' ');
        if ch != '\u{feff}' {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

/// Sanitize multiline live streaming previews (inner thinking, outward reply,
/// peer dialogue, workcell prose) by stripping ANSI/control tokens, `[Turn N]`
/// tags, noisy tracker prefixes, Rich traceback box-drawing lines, and ASCII pipe
/// line gutters **without** dropping lines after line 1.
pub(in crate::desktop::neural::stage) fn sanitize_multiline_live_preview(raw: &str) -> String {
    let normalized = strip_ansi_and_control_chars(raw);
    if normalized.trim().is_empty() {
        return String::new();
    }
    let (hint, voice_clean) = prose::sanitize_live_voice_prose(&normalized);
    let source: &str = if voice_clean.trim().is_empty() {
        match hint.as_deref() {
            Some(h) => h,
            None => return String::new(),
        }
    } else {
        voice_clean.as_ref()
    };

    let mut lines_out: Vec<String> = Vec::new();
    let mut prev_blank = false;
    for raw_line in source.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !lines_out.is_empty() && !prev_blank {
                lines_out.push(String::new());
                prev_blank = true;
            }
            continue;
        }
        let non_ws_count = trimmed.chars().filter(|c| !c.is_whitespace()).count();
        let box_count = trimmed.chars().filter(|&c| is_box_drawing_char(c)).count();
        if non_ws_count > 0 && box_count * 2 >= non_ws_count {
            continue;
        }
        let is_ascii_rule = non_ws_count >= 3
            && trimmed
                .chars()
                .all(|c| c.is_whitespace() || matches!(c, '-' | '=' | '_' | '~' | '+' | '|'));
        if is_ascii_rule {
            continue;
        }
        let line_no_gutter = strip_pipe_line_gutters(raw_line);
        let mut cleaned_line = String::with_capacity(line_no_gutter.len());
        for ch in line_no_gutter.chars() {
            if is_box_drawing_char(ch) {
                cleaned_line.push(' ');
            } else {
                cleaned_line.push(ch);
            }
        }
        let trimmed_clean = cleaned_line.trim_matches('|').trim();
        if trimmed_clean.is_empty() {
            continue;
        }
        lines_out.push(trimmed_clean.to_owned());
        prev_blank = false;
    }
    while lines_out.last().is_some_and(String::is_empty) {
        lines_out.pop();
    }
    lines_out.join("\n")
}

fn split_filename_ext(filename: &str) -> (&str, &str) {
    if let Some(dot) = filename.rfind('.') {
        if dot > 0 {
            let ext = &filename[dot..];
            if ext.len() >= 2 && ext.len() <= 11 && !ext[1..].contains(['/', '\\', ' ']) {
                return (&filename[..dot], ext);
            }
        }
    }
    (filename, "")
}

fn trim_before_ellipsis(s: &str) -> &str {
    let trimmed = s.trim_end_matches(['.', ' ', '_', '-']);
    if !trimmed.is_empty() {
        return trimmed;
    }
    let no_dot = s.trim_end_matches('.');
    if !no_dot.is_empty() {
        no_dot
    } else {
        s
    }
}

/// Character-capped middle elision for filenames that preserves `.ext`, prefers
/// snapping to `-`/`_` token boundaries instead of ugly single-letter fragments
/// (`03-refined-r…ation.md` → `03-refined…md`), and avoids `….ext` / `....`.
pub(crate) fn elide_filename_middle_chars(filename: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(4);
    if filename.chars().count() <= max_chars {
        return filename.to_owned();
    }
    let (stem, ext) = split_filename_ext(filename);
    let stem_chars: Vec<char> = stem.chars().collect();
    let ext_bare = ext.trim_start_matches('.');
    let ext_len = ext_bare.chars().count();

    if !ext_bare.is_empty() && max_chars >= ext_len + 4 && stem_chars.len() >= 4 {
        let prefix_budget = max_chars.saturating_sub(ext_len + 1).max(2);
        let raw_prefix: String = stem_chars.iter().take(prefix_budget).collect();
        // Snap prefix back to a `-`/`_` token boundary if we only lose <= 4 chars
        // (prevents dangling single-letter stubs like `03-refined-r…`).
        let snapped_prefix = if let Some(sep_idx) = raw_prefix.rfind(['-', '_']) {
            let kept = &raw_prefix[..sep_idx];
            let tail_stub_len = raw_prefix[sep_idx + 1..].chars().count();
            if kept.chars().count() >= 4 && tail_stub_len <= 4 {
                kept
            } else {
                raw_prefix.as_str()
            }
        } else {
            raw_prefix.as_str()
        };
        let prefix = trim_before_ellipsis(snapped_prefix);
        return format!("{prefix}…{ext_bare}");
    }

    let chars: Vec<char> = filename.chars().collect();
    let take_n = max_chars.saturating_sub(1).max(1).min(chars.len());
    let prefix_raw: String = chars.iter().take(take_n).collect();
    let prefix = trim_before_ellipsis(&prefix_raw);
    format!("{prefix}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_dock_size_is_docked_for_live_streaming() {
        assert_eq!(DockSize::default(), DockSize::Docked);
        let state = StreamMonitorState::default();
        assert_eq!(state.size, DockSize::Docked);
        assert_eq!(state.mode, DockMode::LiveAndChanges);
    }

    #[test]
    fn sanitize_multiline_live_preview_preserves_paragraphs_and_strips_noise() {
        let raw = "\u{feff}\x1b[32m[Turn 4 · inv-1] Thinking: First paragraph.\r\n\r\n\r\n\x07Second paragraph.\n╭────────╮\n--------\n| 12 | Third line\n│ Fourth line │\n\n\n";
        assert_eq!(
            sanitize_multiline_live_preview(raw),
            "First paragraph.\n\nSecond paragraph.\nThird line\nFourth line"
        );

        // Control- and whitespace-only strings collapse cleanly to empty.
        assert_eq!(sanitize_multiline_live_preview("\x1b[0m \r\n\t\x07 "), "");

        // Bare tool hint without body falls back to humanized cognitive label.
        assert_eq!(
            sanitize_multiline_live_preview("Tools: peer.message"),
            "Messaging peer"
        );

        // Word-boundary char limit never slices mid-word.
        let clipped = clip_words("Alpha bravo charlie delta echo", 18);
        assert_eq!(clipped, "Alpha bravo…");
        assert!(clipped.chars().count() <= 18);

        // Middle filename elision respects max char limit while keeping extension.
        let elided = elide_filename_middle_chars("03-refined-recommendation.md", 16);
        assert!(elided.chars().count() <= 16);
        assert!(elided.ends_with("md"));
        assert!(elided.contains('…'));
    }

    #[test]
    fn recently_received_and_is_animating_3s_stall_gate_stops_idle_repaints() {
        let mut person = PersonaNow::test_fixture("solis", NowState::Thinking);
        person.call_id = Some("call-1".to_owned());
        person.call_stage = "ordinary".to_owned();
        person.live_draft = Some("Drafting architectural synthesis...".to_owned());
        person.stream_bytes = 512;

        let mut model = StageModel::default();
        model.records_generation = 1;
        model.personas.push(person);

        let mut monitor = StreamMonitorState::default();
        monitor.record_sample(&model, 10.0);

        let trace = monitor.trace("solis").expect("solis stream trace recorded");
        assert!(trace.recently_received(11.5));
        assert!(!trace.recently_received(12.5));
        assert!(trace.recently_received_within(12.5, 3.0));
        assert!(!trace.recently_received_within(13.5, 3.0));

        // Within the 3s draft stall window (< 3.0s elapsed), live animation stays active.
        assert!(monitor.is_animating(&model, 12.5));

        // Past 3.0s with unchanged stream bytes, sampling must NOT keep 30 Hz repaints alive.
        monitor.record_sample(&model, 13.5);
        assert!(!monitor.is_animating(&model, 13.5));

        // Fresh incoming bytes resume animation immediately.
        model.personas[0].stream_bytes = 1024;
        monitor.record_sample(&model, 14.0);
        assert!(monitor.is_animating(&model, 14.5));

        // Expanding DeltaSequence / FlowAndOutputs / RawLog hides live views and halts animation.
        monitor.set_size(DockSize::Expanded);
        monitor.mode = DockMode::DeltaSequence;
        assert!(!monitor.is_animating(&model, 14.5));
        monitor.mode = DockMode::RawLog;
        assert!(!monitor.is_animating(&model, 14.5));
        monitor.set_size(DockSize::Ticker);
        monitor.mode = DockMode::LiveAndChanges;
        assert!(monitor.is_animating(&model, 14.5));

        // Post-completion decay animates briefly (< DECAY_WINDOW_SECS) then settles to 0 Hz.
        model.personas[0].state = NowState::Idle;
        model.personas[0].live = false;
        monitor.record_sample(&model, 14.6);
        assert!(monitor.is_animating(&model, 15.0));
        assert!(!monitor.is_animating(&model, 16.7));
    }

    #[test]
    fn strip_ansi_handles_osc_csi_and_two_byte_escapes_in_single_and_multiline() {
        // OSC-8 hyperlink (BEL terminator), OSC window title (ST terminator),
        // 2-byte ESC sequences, 3-byte charset sequence, and CSI colors.
        let osc_bel = "\x1b]8;;https://example.com\x07Docs\x1b]8;;\x07";
        let osc_st = "\x1b]0;Window Title\x1b\\Ready";
        let two_byte = "\x1b7\x1b8\x1b=\x1b(B\x1b[31mBuild failed\x1b[0m\x1b>";

        assert_eq!(sanitize_multiline_live_preview(osc_bel), "Docs");
        assert_eq!(sanitize_multiline_live_preview(osc_st), "Ready");
        assert_eq!(sanitize_multiline_live_preview(two_byte), "Build failed");

        // Single-line preview also strips CSI, OSC, and 2-byte escapes cleanly.
        assert_eq!(
            sanitize_single_line_preview("Runner failure · \x1b[31m\x1b]8;;file:///a\x07Boom\x1b]8;;\x07\x1b[0m"),
            "Runner failure · Boom"
        );
        assert_eq!(
            sanitize_single_line_preview("\x1b]0;Title\x1b\\\x1b=Exit code 1\x1b>"),
            "Exit code 1"
        );

        // Multi-byte UTF-8 immediately after ESC ( stays strictly on char boundary.
        assert_eq!(sanitize_single_line_preview("\x1b(🦀ok"), "🦀ok");
    }
}
