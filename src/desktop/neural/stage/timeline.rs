//! Bottom activity log / raw timeline: keyed on `timeline_generation` so 80ms
//! stream ticks never rescan historical events. Renders borderless underline
//! kind tabs, an interactive persona-colored scrubber with a live pulsing teal
//! beacon, and virtualized instrument-tape event rows with `HH:MM:SS` timestamps.
use super::{
    clock,
    model::{clip, Entry, EntryKind, Node, PersonaNow, StageModel, Timeline, WorkcellSummary},
    stream, Actions, Focus, View,
};
use crate::desktop::{
    design, document,
    fmt::{clock_hms, format_count},
    theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText,
    Sense, Shape, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{collections::BTreeSet, sync::Arc};

const TEAL: Color32 = Color32::from_rgb(103, 198, 185);
const PURPLE: Color32 = Color32::from_rgb(172, 150, 221);
const CORAL: Color32 = Color32::from_rgb(237, 133, 130);
const INDIGO: Color32 = Color32::from_rgb(0x63, 0x66, 0xF1);
const ROW_HEIGHT: f32 = 22.0_f32;
const ROW_SPACING: f32 = 1.0_f32;
const MAX_ROWS: usize = 2000;
const MAX_BUCKETS: usize = 96;
const TIMESTAMP_COL_WIDTH: f32 = 52.0_f32;
const EVENT_TAG_WIDTH: f32 = 44.0_f32;
const HUMAN_BROADCAST_WINDOW_SECS: i64 = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum KindFilter {
    #[default]
    All,
    Errors,
    Dialogue,
    Deliveries,
    Tools,
    Outcomes,
    Agreements,
}

impl KindFilter {
    const ALL: [Self; 7] = [
        Self::All,
        Self::Errors,
        Self::Dialogue,
        Self::Deliveries,
        Self::Tools,
        Self::Outcomes,
        Self::Agreements,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Errors => "Errors",
            Self::Dialogue => "Dialogue",
            Self::Deliveries => "Deliveries",
            Self::Tools => "Tools",
            Self::Outcomes => "Outcomes",
            Self::Agreements => "Agreements",
        }
    }

    fn tone(self, p: theme::Palette) -> Color32 {
        match self {
            Self::All => p.accent,
            Self::Errors => CORAL,
            Self::Dialogue => p.accent,
            Self::Deliveries => TEAL,
            Self::Tools => PURPLE,
            Self::Outcomes => theme::GREEN,
            Self::Agreements => INDIGO,
        }
    }

    fn matches_entry(self, e: &Entry) -> bool {
        match self {
            Self::All => true,
            Self::Errors => is_error_entry(e),
            Self::Dialogue => matches!(e.kind_group, EntryKind::Dialogue),
            Self::Deliveries => matches!(e.kind_group, EntryKind::Delivery),
            Self::Tools => matches!(e.kind_group, EntryKind::Tool),
            Self::Outcomes => matches!(e.kind_group, EntryKind::Outcome),
            Self::Agreements => matches!(e.kind_group, EntryKind::Agreement),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FilterCounts {
    all: usize,
    errors: usize,
    dialogue: usize,
    deliveries: usize,
    tools: usize,
    outcomes: usize,
    agreements: usize,
}

impl FilterCounts {
    fn for_kind(self, kind: KindFilter) -> usize {
        match kind {
            KindFilter::All => self.all,
            KindFilter::Errors => self.errors,
            KindFilter::Dialogue => self.dialogue,
            KindFilter::Deliveries => self.deliveries,
            KindFilter::Tools => self.tools,
            KindFilter::Outcomes => self.outcomes,
            KindFilter::Agreements => self.agreements,
        }
    }

    fn tally(&mut self, e: &Entry) {
        self.all += 1;
        if is_error_entry(e) {
            self.errors += 1;
        }
        match e.kind_group {
            EntryKind::Dialogue => self.dialogue += 1,
            EntryKind::Delivery => self.deliveries += 1,
            EntryKind::Tool => self.tools += 1,
            EntryKind::Outcome => self.outcomes += 1,
            EntryKind::Agreement => self.agreements += 1,
            EntryKind::System => {}
        }
    }
}

#[derive(Clone, Debug)]
struct TimelineRow {
    timeline_idx: usize,
    paired_pause_idx: Option<usize>,
    /// Additional timeline indices merged into this row when a human broadcast
    /// message was fanned out to multiple distinct persona recipients.
    grouped_indices: Vec<usize>,
}

#[derive(PartialEq, Eq)]
struct CacheKey {
    timeline_generation: u64,
    timeline_len: usize,
    scope_work: Option<String>,
    filter: KindFilter,
    quiet: bool,
    follow_focus: bool,
    focus_node: Option<Node>,
    bucket_count: usize,
}

impl CacheKey {
    #[allow(clippy::too_many_arguments)]
    fn matches_base(
        &self,
        timeline_generation: u64,
        timeline_len: usize,
        scope_work: Option<&str>,
        quiet: bool,
        follow_focus: bool,
        focus_node: Option<&Node>,
    ) -> bool {
        self.timeline_generation == timeline_generation
            && self.timeline_len == timeline_len
            && self.scope_work.as_deref() == scope_work
            && self.quiet == quiet
            && self.follow_focus == follow_focus
            && self.focus_node.as_ref() == focus_node
    }
}

struct ExpandedCache {
    key: CacheKey,
    counts: FilterCounts,
    scoped_total: usize,
    raw_count: usize,
    truncated: bool,
    /// Filter-independent collapsed rows so switching `KindFilter` tabs avoids
    /// re-scanning `model.timeline` and re-running `collapse_timeline_rows`.
    all_collapsed: Vec<TimelineRow>,
    rows: Vec<TimelineRow>,
    row_bucket: Vec<u16>,
    t_min: i64,
    t_max: i64,
    buckets: Vec<Bucket>,
}

#[derive(PartialEq, Eq)]
struct HeaderStatsCacheKey {
    timeline_generation: u64,
    timeline_len: usize,
    first_event_seq: Option<i64>,
    last_event_seq: Option<i64>,
    scope_work: Option<String>,
    quiet: bool,
    follow_focus: bool,
    focus_node: Option<Node>,
}

impl HeaderStatsCacheKey {
    #[allow(clippy::too_many_arguments)]
    fn matches(
        &self,
        timeline_generation: u64,
        timeline_len: usize,
        first_event_seq: Option<i64>,
        last_event_seq: Option<i64>,
        scope_work: Option<&str>,
        quiet: bool,
        follow_focus: bool,
        focus_node: Option<&Node>,
    ) -> bool {
        self.timeline_generation == timeline_generation
            && self.timeline_len == timeline_len
            && self.first_event_seq == first_event_seq
            && self.last_event_seq == last_event_seq
            && self.scope_work.as_deref() == scope_work
            && self.quiet == quiet
            && self.follow_focus == follow_focus
            && self.focus_node.as_ref() == focus_node
    }

    fn matches_scope(
        &self,
        scope_work: Option<&str>,
        quiet: bool,
        follow_focus: bool,
        focus_node: Option<&Node>,
    ) -> bool {
        self.scope_work.as_deref() == scope_work
            && self.quiet == quiet
            && self.follow_focus == follow_focus
            && self.focus_node.as_ref() == focus_node
    }
}

struct HeaderStatsCache {
    key: HeaderStatsCacheKey,
    /// Snapshot of the timeline used to compute these stats, enabling O(Δ)
    /// rolling-window eviction accounting once `TIMELINE_MAX_ENTRIES` is reached.
    timeline: Option<Arc<Timeline>>,
    event_count: usize,
    error_count: usize,
    raw_count: usize,
    truncated: bool,
}

#[derive(Default)]
pub(crate) struct State {
    /// Active event-kind filter tab.
    filter: KindFilter,
    /// Only rows touching the focused node.
    pub follow_focus: bool,
    /// Last non-event focus node so clicking/scrubbing an event row keeps the filter anchored.
    pinned_focus: Option<Node>,
    /// Include appraisal and bootstrap bookkeeping.
    pub quiet: bool,
    /// Event sequence selected from the visual scrubber or external focus change, consumed to scroll into view.
    scrub_seq: Option<i64>,
    /// Last observed `Focus::Event(seq)` so external focus updates sync list scroll cleanly.
    last_focused_event_seq: Option<i64>,
    /// Visible row range `(start, end)` from the most recent virtualized table render.
    visible_row_range: Option<(usize, usize)>,
    /// Cached expanded rows and scrubber buckets.
    cache: Option<ExpandedCache>,
    /// Cached `(event_count, error_count)` for the Live Dock header tab readout so
    /// non-`RawLog` tabs never rescan `model.timeline` on 30 Hz stream ticks.
    header_stats_cache: Option<HeaderStatsCache>,
    /// Cached width of `"00:00:00"` keyed by `theme::galley_epoch`.
    cached_time_col_w: Option<(u64, f32)>,
    #[cfg(test)]
    rolling_fast_path_hits: usize,
}

fn norm_actor_target(target: &str) -> &str {
    let trimmed = target.trim();
    trimmed.strip_prefix("persona:").unwrap_or(trimmed)
}

fn is_human_broadcast_candidate(e: &Entry) -> bool {
    let is_human_msg = e.kind == "user_message"
        || (e.kind == "message" && e.actor.eq_ignore_ascii_case("user"));
    if !is_human_msg {
        return false;
    }
    let target = norm_actor_target(&e.target);
    !target.is_empty() && target != "*" && target != e.actor
}

fn entry_message_body(e: &Entry) -> &str {
    let ft = e.full_text.trim();
    if !ft.is_empty() {
        ft
    } else {
        e.summary.trim()
    }
}

fn grouped_recipient_ids<'a>(
    timeline: &'a Timeline,
    primary: &'a Entry,
    grouped_indices: &[usize],
) -> Vec<&'a str> {
    let mut ids: Vec<&'a str> = Vec::with_capacity(grouped_indices.len().saturating_add(1));
    // Walk oldest -> newest so recipient order matches the broadcast's work-member order.
    for &idx in grouped_indices.iter().rev() {
        if let Some(e) = timeline.get(idx) {
            let t = norm_actor_target(&e.target);
            if !t.is_empty() && !ids.contains(&t) {
                ids.push(t);
            }
        }
    }
    let pt = norm_actor_target(&primary.target);
    if !pt.is_empty() && !ids.contains(&pt) {
        ids.push(pt);
    }
    ids
}

fn format_grouped_target_label(
    model: &StageModel,
    primary: &Entry,
    recipient_ids: &[&str],
) -> String {
    let n = recipient_ids.len();
    let covers_all_work_members = !primary.work.is_empty()
        && model.work(&primary.work).is_some_and(|w| {
            !w.members.is_empty()
                && w.members
                    .iter()
                    .all(|m| recipient_ids.contains(&m.as_str()))
        });
    if covers_all_work_members || n >= 3 {
        format!("→ Everyone ({n})")
    } else {
        let names: Vec<&str> = recipient_ids.iter().map(|id| model.label(id)).collect();
        format!("→ {}", names.join(", "))
    }
}

/// Collapse duplicate `runner_failure` + `control_changed` (persona paused) rows
/// emitted for the same work/target within 3 seconds, and group multi-recipient
/// human broadcast messages sent with the exact same text & work within 5 seconds
/// into a single combined row.
fn collapse_timeline_rows(timeline: &Timeline, raw_indices: &[usize]) -> Vec<TimelineRow> {
    let mut rows: Vec<TimelineRow> = Vec::with_capacity(raw_indices.len());
    let mut failure_slots: Vec<(usize, &str, &str, i64)> = Vec::new();
    let mut pending_controls: Vec<(usize, &str, &str, i64)> = Vec::new();
    let mut absorbed_controls: BTreeSet<usize> = BTreeSet::new();

    // First pass: map runner_failure positions and match against control_changed rows.
    for (pos, &idx) in raw_indices.iter().enumerate() {
        let Some(e) = timeline.get(idx) else {
            continue;
        };
        if e.kind == "runner_failure" {
            failure_slots.push((pos, e.work.as_str(), norm_actor_target(&e.target), e.created));
        } else if e.kind == "control_changed" && (e.actor == "runtime" || e.actor.is_empty()) {
            pending_controls.push((idx, e.work.as_str(), norm_actor_target(&e.target), e.created));
        }
    }

    let mut paired_for_pos: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    for &(cc_idx, cc_work, cc_target, cc_ts) in &pending_controls {
        if let Some(&(rf_pos, _, _, _)) = failure_slots.iter().find(|&&(rf_pos, rf_w, rf_t, rf_ts)| {
            !paired_for_pos.contains_key(&rf_pos)
                && (rf_w == cc_work || rf_w.is_empty() || cc_work.is_empty())
                && rf_t == cc_target
                && (rf_ts - cc_ts).abs() <= 3
        }) {
            paired_for_pos.insert(rf_pos, cc_idx);
            absorbed_controls.insert(cc_idx);
        }
    }

    // Active recent human-broadcast row positions (newest-first, bounded to recent window).
    let mut open_broadcast_rows: Vec<usize> = Vec::new();

    for (pos, &idx) in raw_indices.iter().enumerate() {
        if absorbed_controls.contains(&idx) {
            continue;
        }
        if let Some(e) = timeline.get(idx) {
            let body = entry_message_body(e);
            if is_human_broadcast_candidate(e) && !body.is_empty() {
                let target = norm_actor_target(&e.target);
                open_broadcast_rows.retain(|&row_pos| {
                    timeline
                        .get(rows[row_pos].timeline_idx)
                        .is_some_and(|anchor| anchor.created.saturating_sub(e.created) <= 15)
                });
                let matched_row = open_broadcast_rows.iter().rev().copied().find(|&row_pos| {
                    let row_item = &rows[row_pos];
                    let Some(anchor) = timeline.get(row_item.timeline_idx) else {
                        return false;
                    };
                    if anchor.kind != e.kind
                        || anchor.work != e.work
                        || !anchor.actor.eq_ignore_ascii_case(&e.actor)
                        || entry_message_body(anchor) != body
                        || anchor.created.abs_diff(e.created) > HUMAN_BROADCAST_WINDOW_SECS as u64
                    {
                        return false;
                    }
                    // Only merge distinct recipients; repeated DMs to the same persona stay separate.
                    if norm_actor_target(&anchor.target) == target {
                        return false;
                    }
                    !row_item.grouped_indices.iter().any(|&g_idx| {
                        timeline
                            .get(g_idx)
                            .is_some_and(|ge| norm_actor_target(&ge.target) == target)
                    })
                });
                if let Some(row_pos) = matched_row {
                    rows[row_pos].grouped_indices.push(idx);
                    continue;
                }
                let row_pos = rows.len();
                rows.push(TimelineRow {
                    timeline_idx: idx,
                    paired_pause_idx: paired_for_pos.get(&pos).copied(),
                    grouped_indices: Vec::new(),
                });
                open_broadcast_rows.push(row_pos);
                if open_broadcast_rows.len() > 24 {
                    open_broadcast_rows.remove(0);
                }
                continue;
            }
        }
        rows.push(TimelineRow {
            timeline_idx: idx,
            paired_pause_idx: paired_for_pos.get(&pos).copied(),
            grouped_indices: Vec::new(),
        });
    }
    rows
}

fn collect_scoped_collapsed_rows(
    model: &StageModel,
    scope_work: Option<&str>,
    quiet: bool,
    follow_focus: bool,
    focus_node: Option<&Node>,
) -> (Vec<TimelineRow>, usize, usize, bool) {
    let raw_cap = MAX_ROWS.saturating_add(256);
    let mut raw: Vec<usize> = Vec::with_capacity(model.timeline.len().min(raw_cap));
    let mut truncated = false;
    for (idx, e) in model.timeline.iter().enumerate().rev() {
        if scope_work.is_some_and(|w| e.work != w) {
            continue;
        }
        if !quiet && e.is_quiet() {
            continue;
        }
        if follow_focus && !focus_node.is_none_or(|n| e.touches(n)) {
            continue;
        }
        if raw.len() == raw_cap {
            truncated = true;
            break;
        }
        raw.push(idx);
    }
    let raw_count = raw.len();
    let mut collapsed = collapse_timeline_rows(&model.timeline, &raw);
    if collapsed.len() > MAX_ROWS {
        collapsed.truncate(MAX_ROWS);
        truncated = true;
    }
    let total = collapsed.len();
    (collapsed, total, raw_count, truncated)
}

impl State {
    fn ensure_expanded_cache(
        &mut self,
        model: &StageModel,
        scope_work: Option<&str>,
        focus: &Focus,
        bucket_count: usize,
    ) {
        let fallback_focus = if self.follow_focus && self.pinned_focus.is_none() {
            focus.node(model)
        } else {
            None
        };
        let focus_node = if self.follow_focus {
            self.pinned_focus.as_ref().or(fallback_focus.as_ref())
        } else {
            None
        };
        let timeline_generation = model.timeline_generation;
        let timeline_len = model.timeline.len();
        if let Some(cache) = self.cache.as_mut() {
            if cache.key.matches_base(
                timeline_generation,
                timeline_len,
                scope_work,
                self.quiet,
                self.follow_focus,
                focus_node,
            ) {
                if cache.key.filter != self.filter {
                    cache.key.filter = self.filter;
                    cache.key.bucket_count = bucket_count;
                    let mut rows: Vec<TimelineRow> = Vec::with_capacity(cache.all_collapsed.len());
                    let mut t_min = i64::MAX;
                    let mut t_max = i64::MIN;
                    for row_item in &cache.all_collapsed {
                        let Some(e) = model.timeline.get(row_item.timeline_idx) else {
                            continue;
                        };
                        if self.filter.matches_entry(e) {
                            t_min = t_min.min(e.created);
                            t_max = t_max.max(e.created);
                            rows.push(row_item.clone());
                        }
                    }
                    if rows.is_empty() {
                        t_min = 0;
                        t_max = 0;
                    }
                    let (buckets, row_bucket) =
                        build_adaptive_buckets(&model.timeline, &rows, bucket_count);
                    cache.rows = rows;
                    cache.t_min = t_min;
                    cache.t_max = t_max;
                    cache.buckets = buckets;
                    cache.row_bucket = row_bucket;
                } else if cache.key.bucket_count != bucket_count {
                    cache.key.bucket_count = bucket_count;
                    let (buckets, row_bucket) =
                        build_adaptive_buckets(&model.timeline, &cache.rows, bucket_count);
                    cache.buckets = buckets;
                    cache.row_bucket = row_bucket;
                }
                return;
            }
        }

        let (all_collapsed, scoped_total, raw_count, truncated) = collect_scoped_collapsed_rows(
            model,
            scope_work,
            self.quiet,
            self.follow_focus,
            focus_node,
        );

        let mut counts = FilterCounts::default();
        let mut rows: Vec<TimelineRow> = Vec::with_capacity(all_collapsed.len());
        let mut t_min = i64::MAX;
        let mut t_max = i64::MIN;
        for row_item in &all_collapsed {
            let Some(e) = model.timeline.get(row_item.timeline_idx) else {
                continue;
            };
            counts.tally(e);
            if self.filter.matches_entry(e) {
                t_min = t_min.min(e.created);
                t_max = t_max.max(e.created);
                rows.push(row_item.clone());
            }
        }
        if rows.is_empty() {
            t_min = 0;
            t_max = 0;
        }
        let (buckets, row_bucket) = build_adaptive_buckets(&model.timeline, &rows, bucket_count);
        let key_focus_node = focus_node.cloned();
        self.cache = Some(ExpandedCache {
            key: CacheKey {
                timeline_generation,
                timeline_len,
                scope_work: scope_work.map(str::to_owned),
                filter: self.filter,
                quiet: self.quiet,
                follow_focus: self.follow_focus,
                focus_node: key_focus_node,
                bucket_count,
            },
            counts,
            scoped_total,
            raw_count,
            truncated,
            all_collapsed,
            rows,
            row_bucket,
            t_min,
            t_max,
            buckets,
        });
    }
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let n = needle.len();
    if n == 0 || haystack.len() < n {
        return false;
    }
    haystack
        .as_bytes()
        .windows(n)
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

fn is_local_cancellation_entry(e: &Entry) -> bool {
    if !matches!(e.kind.as_str(), "provider_failure" | "runner_failure")
        && !e.kind.contains("failure")
    {
        return false;
    }
    contains_ascii_ci(&e.summary, "local cancellation")
        || contains_ascii_ci(&e.full_text, "local cancellation")
}

fn muted_amber_tone(p: theme::Palette) -> Color32 {
    p.amber.lerp_to_gamma(p.muted, 0.25_f32)
}

fn humanize_timeline_summary(view: &View, input: &str) -> String {
    let mut s = if input.contains("wake_at_unix") {
        input
            .replace("wake_at_unix_secs", "wake timer")
            .replace("wake_at_unix", "wake timer")
    } else {
        input.to_owned()
    };

    if s.contains("work:") {
        let mut replaced = String::with_capacity(s.len());
        let mut cursor = 0usize;
        while let Some(rel) = s[cursor..].find("work:") {
            let start = cursor + rel;
            let left_ok = start == 0 || !s.as_bytes()[start - 1].is_ascii_alphanumeric();
            replaced.push_str(&s[cursor..start]);
            if !left_ok {
                replaced.push_str("work:");
                cursor = start + 5;
                continue;
            }
            let id_start = start + 5;
            let mut id_end = id_start;
            let bytes = s.as_bytes();
            while id_end < bytes.len()
                && (bytes[id_end].is_ascii_alphanumeric()
                    || matches!(bytes[id_end], b'-' | b'_' | b'@' | b'.'))
            {
                id_end += 1;
            }
            let raw_id = s[id_start..id_end].trim_end_matches('.');
            let consumed_end = id_start + raw_id.len();
            if !raw_id.is_empty() {
                let base_id = raw_id.split('@').next().unwrap_or(raw_id);
                let full_handle = format!("work:{base_id}");
                let resolved = view
                    .model
                    .work(base_id)
                    .or_else(|| view.model.work(&full_handle))
                    .map(|w| w.title.as_str())
                    .filter(|t| !t.trim().is_empty());
                if let Some(title) = resolved {
                    replaced.push_str(&format!("“{}”", clip(title, 36)));
                } else if raw_id.starts_with("work-") {
                    replaced.push_str("this work");
                } else {
                    replaced.push_str(&s[start..consumed_end]);
                }
                cursor = consumed_end;
            } else {
                replaced.push_str("work:");
                cursor = id_start;
            }
        }
        replaced.push_str(&s[cursor..]);
        s = replaced;
    }

    if s.contains(']') {
        let mut cleaned = String::with_capacity(s.len());
        let mut open_brackets = 0usize;
        for ch in s.chars() {
            match ch {
                '[' => {
                    open_brackets += 1;
                    cleaned.push(ch);
                }
                ']' => {
                    if open_brackets > 0 {
                        open_brackets -= 1;
                        cleaned.push(ch);
                    }
                }
                _ => cleaned.push(ch),
            }
        }
        s = cleaned;
    }

    s
}

fn format_entry_summary(view: &View, e: &Entry) -> String {
    let raw = if !e.summary.is_empty() {
        e.summary.as_str()
    } else {
        e.full_text.as_str()
    };
    let sanitized = humanize_timeline_summary(
        view,
        &stream::sanitize_single_line_preview(&stream::strip_workspace_prefixes(raw, view.root)),
    );
    if !is_local_cancellation_entry(e) {
        return sanitized;
    }
    let stripped = sanitized
        .strip_prefix("Provider failure · ")
        .or_else(|| sanitized.strip_prefix("Runner failure · "))
        .or_else(|| sanitized.strip_prefix("Provider failure"))
        .or_else(|| sanitized.strip_prefix("Runner failure"))
        .unwrap_or(&sanitized)
        .trim();
    let detail = stripped
        .strip_prefix("direct provider attempt failed:")
        .unwrap_or(stripped)
        .trim();
    if detail.is_empty() {
        "Call cancelled (paused)".to_owned()
    } else {
        format!("Call cancelled (paused) · {detail}")
    }
}

fn is_error_pause_control(e: &Entry) -> bool {
    if e.kind != "control_changed" || e.actor != "runtime" {
        return false;
    }
    const NEEDLES: [&str; 8] = [
        "pause",
        "cancel",
        "fail",
        "error",
        "exception",
        "rejected",
        "traceback",
        "quota",
    ];
    let check = |s: &str| NEEDLES.iter().any(|needle| contains_ascii_ci(s, needle));
    check(&e.summary) || check(&e.full_text)
}

fn is_error_entry(e: &Entry) -> bool {
    if is_local_cancellation_entry(e) {
        return false;
    }
    matches!(
        e.kind.as_str(),
        "decision_rejected"
            | "provider_failure"
            | "runner_failure"
            | "appraisal_skipped"
            | "recovered_invocation"
    ) || e.kind.contains("failure")
        || e.kind.contains("error")
        || (e.kind == "delivery_check" && e.summary.starts_with("Check failed"))
        || is_error_pause_control(e)
}

fn is_collapsible_header_entry(e: &Entry) -> bool {
    e.kind == "runner_failure"
        || (e.kind == "control_changed" && (e.actor == "runtime" || e.actor.is_empty()))
        || is_human_broadcast_candidate(e)
}

/// Fast O(1)-cached & O(Δ)-incremental `(event_count, error_count)` readout for the Live Dock header & Raw Log tab.
pub(crate) fn raw_log_header_stats(view: &View, state: &mut State) -> (usize, usize) {
    raw_log_header_stats_for_model(view.model, view.scope_work, state)
}

fn raw_log_header_stats_for_model(
    model: &StageModel,
    scope_work: Option<&str>,
    state: &mut State,
) -> (usize, usize) {
    let timeline_generation = model.timeline_generation;
    let timeline_len = model.timeline.len();
    let first_event_seq = model.timeline.first().map(|e| e.seq);
    let last_event_seq = model.timeline.last().map(|e| e.seq);
    let focus_node = if state.follow_focus {
        state.pinned_focus.as_ref()
    } else {
        None
    };

    if let Some(cache) = state.cache.as_ref() {
        if cache.key.timeline_generation == timeline_generation
            && cache.key.timeline_len == timeline_len
            && cache.key.scope_work.as_deref() == scope_work
            && cache.key.quiet == state.quiet
            && cache.key.follow_focus == state.follow_focus
            && cache.key.focus_node.as_ref() == focus_node
        {
            let event_count = cache.counts.all;
            let error_count = cache.counts.errors;
            let need_seed = !state.header_stats_cache.as_ref().is_some_and(|c| {
                c.key.matches(
                    timeline_generation,
                    timeline_len,
                    first_event_seq,
                    last_event_seq,
                    scope_work,
                    state.quiet,
                    state.follow_focus,
                    focus_node,
                )
            });
            if need_seed {
                state.header_stats_cache = Some(HeaderStatsCache {
                    key: HeaderStatsCacheKey {
                        timeline_generation,
                        timeline_len,
                        first_event_seq,
                        last_event_seq,
                        scope_work: scope_work.map(str::to_owned),
                        quiet: state.quiet,
                        follow_focus: state.follow_focus,
                        focus_node: focus_node.cloned(),
                    },
                    timeline: Some(Arc::clone(&model.timeline)),
                    event_count,
                    error_count,
                    raw_count: cache.raw_count,
                    truncated: cache.truncated,
                });
            }
            return (event_count, error_count);
        }
    }

    if let Some(cached) = state.header_stats_cache.as_mut() {
        if cached.key.matches(
            timeline_generation,
            timeline_len,
            first_event_seq,
            last_event_seq,
            scope_work,
            state.quiet,
            state.follow_focus,
            focus_node,
        ) {
            return (cached.event_count, cached.error_count);
        }

        // Incremental O(Δ) fast-path for both append-only updates and steady-state
        // rolling-window eviction at `TIMELINE_MAX_ENTRIES = 2_000`: inspect only
        // evicted head entries and newly appended tail entries.
        let prev_len = cached.key.timeline_len;
        let delivery_focus_safe = !state.follow_focus
            || !matches!(focus_node, Some(Node::Delivery(_)))
            || timeline_generation == cached.key.timeline_generation.wrapping_add(1);
        let scope_matches = cached.key.matches_scope(
            scope_work,
            state.quiet,
            state.follow_focus,
            focus_node,
        );
        let rolling_window: Option<(usize, usize)> = if scope_matches && delivery_focus_safe {
            if prev_len == 0 {
                (timeline_len > 0).then_some((0, 0))
            } else {
                match (
                    cached.timeline.as_deref(),
                    cached.key.first_event_seq,
                    cached.key.last_event_seq,
                    first_event_seq,
                    last_event_seq,
                ) {
                    (
                        Some(prev_tl),
                        Some(prev_first),
                        Some(prev_last),
                        Some(cur_first),
                        Some(cur_last),
                    ) if cur_first >= prev_first && cur_last > prev_last => model
                        .timeline
                        .binary_search_by_seq(prev_last)
                        .ok()
                        .and_then(|prev_last_pos| {
                            let kept = prev_last_pos + 1;
                            let evicted = prev_len.checked_sub(kept)?;
                            (prev_tl.get(evicted).map(|e| e.seq) == Some(cur_first))
                                .then_some((evicted, kept))
                        }),
                    _ => None,
                }
            }
        } else {
            None
        };
        if let Some((evicted, tail_start)) = rolling_window {
            let raw_cap = MAX_ROWS.saturating_add(256);
            let mut removed_events = 0usize;
            let mut removed_errors = 0usize;
            let mut added_events = 0usize;
            let mut added_errors = 0usize;
            let mut saw_collapsible = false;

            if evicted > 0 {
                if let Some(prev_tl) = cached.timeline.as_deref() {
                    for idx in 0..evicted {
                        let Some(e) = prev_tl.get(idx) else {
                            saw_collapsible = true;
                            break;
                        };
                        if scope_work.is_some_and(|w| e.work != w) {
                            continue;
                        }
                        if !state.quiet && e.is_quiet() {
                            continue;
                        }
                        if state.follow_focus && !focus_node.is_none_or(|n| e.touches(n)) {
                            continue;
                        }
                        if is_collapsible_header_entry(e) {
                            saw_collapsible = true;
                            break;
                        }
                        removed_events += 1;
                        if is_error_entry(e) {
                            removed_errors += 1;
                        }
                    }
                } else {
                    saw_collapsible = true;
                }
            }

            if !saw_collapsible {
                for idx in tail_start..timeline_len {
                    let Some(e) = model.timeline.get(idx) else {
                        saw_collapsible = true;
                        break;
                    };
                    if scope_work.is_some_and(|w| e.work != w) {
                        continue;
                    }
                    if !state.quiet && e.is_quiet() {
                        continue;
                    }
                    if state.follow_focus && !focus_node.is_none_or(|n| e.touches(n)) {
                        continue;
                    }
                    if is_collapsible_header_entry(e) {
                        saw_collapsible = true;
                        break;
                    }
                    added_events += 1;
                    if is_error_entry(e) {
                        added_errors += 1;
                    }
                }
            }

            let unchanged_in_scope =
                evicted == 0 && removed_events == 0 && added_events == 0 && !saw_collapsible;
            if unchanged_in_scope {
                cached.key.timeline_generation = timeline_generation;
                cached.key.timeline_len = timeline_len;
                cached.key.first_event_seq = first_event_seq;
                cached.key.last_event_seq = last_event_seq;
                cached.timeline = Some(Arc::clone(&model.timeline));
                let out = (cached.event_count, cached.error_count);
                #[cfg(test)]
                {
                    state.rolling_fast_path_hits += 1;
                }
                return out;
            }
            if !saw_collapsible && !cached.truncated {
                let next_events = cached
                    .event_count
                    .checked_sub(removed_events)
                    .and_then(|v| v.checked_add(added_events));
                let next_errors = cached
                    .error_count
                    .checked_sub(removed_errors)
                    .and_then(|v| v.checked_add(added_errors));
                let next_raw = cached
                    .raw_count
                    .checked_sub(removed_events)
                    .and_then(|v| v.checked_add(added_events));
                match (next_events, next_errors, next_raw) {
                    (Some(ne), Some(nerr), Some(nr)) if ne <= MAX_ROWS && nr <= raw_cap => {
                        cached.event_count = ne;
                        cached.error_count = nerr;
                        cached.raw_count = nr;
                        cached.key.timeline_generation = timeline_generation;
                        cached.key.timeline_len = timeline_len;
                        cached.key.first_event_seq = first_event_seq;
                        cached.key.last_event_seq = last_event_seq;
                        cached.timeline = Some(Arc::clone(&model.timeline));
                        #[cfg(test)]
                        {
                            state.rolling_fast_path_hits += 1;
                        }
                        return (ne, nerr);
                    }
                    _ => {}
                }
            }
        }
    }

    let (collapsed, _, raw_count, truncated) = collect_scoped_collapsed_rows(
        model,
        scope_work,
        state.quiet,
        state.follow_focus,
        focus_node,
    );
    let mut errors = 0usize;
    for row_item in &collapsed {
        if model
            .timeline
            .get(row_item.timeline_idx)
            .is_some_and(|e| is_error_entry(e))
        {
            errors += 1;
        }
    }
    let event_count = collapsed.len();
    state.header_stats_cache = Some(HeaderStatsCache {
        key: HeaderStatsCacheKey {
            timeline_generation,
            timeline_len,
            first_event_seq,
            last_event_seq,
            scope_work: scope_work.map(str::to_owned),
            quiet: state.quiet,
            follow_focus: state.follow_focus,
            focus_node: focus_node.cloned(),
        },
        timeline: Some(Arc::clone(&model.timeline)),
        event_count,
        error_count: errors,
        raw_count,
        truncated,
    });
    (event_count, errors)
}

fn has_focus_node(focus: &Focus, model: &StageModel) -> bool {
    match focus {
        Focus::None => false,
        Focus::Persona(_) | Focus::Work(_) | Focus::Outcome(_) | Focus::Delivery(_) => true,
        Focus::Event(seq) => model.entry(*seq).is_some(),
        Focus::Request(r) => model.need(r).and_then(|n| n.work.as_deref()).is_some(),
    }
}

fn scrubber_bucket_count(available_width: f32) -> usize {
    let width = if available_width.is_finite() {
        available_width.max(64.0_f32)
    } else {
        64.0_f32
    };
    let inner_width = (width - 8.0_f32).max(0.0_f32);
    ((inner_width / 5.0_f32).floor() as usize).clamp(16, MAX_BUCKETS)
}

fn find_row_pos(timeline: &Timeline, rows: &[TimelineRow], seq: i64) -> Option<usize> {
    if let Ok(pos) = rows.binary_search_by(|r| {
        timeline
            .get(r.timeline_idx)
            .map_or(std::cmp::Ordering::Greater, |e| seq.cmp(&e.seq))
    }) {
        return Some(pos);
    }
    rows.iter().position(|r| {
        r.paired_pause_idx
            .and_then(|idx| timeline.get(idx))
            .is_some_and(|e| e.seq == seq)
            || r.grouped_indices
                .iter()
                .filter_map(|&idx| timeline.get(idx))
                .any(|e| e.seq == seq)
    })
}

fn format_event_time(created: i64, now_unix: i64, latest_ts: i64) -> String {
    let recent_wall = now_unix > 0 && now_unix.saturating_sub(created) <= 86_400;
    let recent_session = latest_ts > 0 && latest_ts.saturating_sub(created) <= 3_600;
    if recent_wall || recent_session {
        clock_hms(created)
    } else {
        clock(created)
    }
}

fn live_scoped_personas<'a>(view: &View<'a>) -> Vec<&'a PersonaNow> {
    let model = view.model;
    if model.pulse.live == 0 && model.pulse.calls == 0 && model.pulse.tools == 0 {
        return Vec::new();
    }
    let mut live: Vec<&PersonaNow> = match view.scope_work {
        Some(wid) => {
            let member_ids: BTreeSet<&str> = model
                .work(wid)
                .map(|w| w.members.iter().map(String::as_str).collect())
                .unwrap_or_default();
            model
                .personas
                .iter()
                .filter(|pr| {
                    pr.work.as_deref() == Some(wid)
                        || pr.works.iter().any(|w| w == wid)
                        || member_ids.contains(pr.id.as_str())
                })
                .map(|pr| model.persona_for_scope(&pr.id, Some(wid)).unwrap_or(pr))
                .filter(|pr| pr.state.is_live())
                .collect()
        }
        None => model.personas.iter().filter(|pr| pr.state.is_live()).collect(),
    };
    live.sort_by(|a, b| {
        a.live_draft
            .is_none()
            .cmp(&b.live_draft.is_none())
            .then_with(|| a.state.cmp(&b.state))
            .then_with(|| a.label.cmp(&b.label))
    });
    live
}

/// Paint the timeline embedded inside the Always-Live Bottom Dock (`Raw Log` tab).
pub(crate) fn show_embedded(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let dark = ui.visuals().dark_mode;
    let p = theme::Palette::new(dark);
    show_expanded_body(ui, view, state, focus, actions, p, dark);
}

fn show_expanded_body(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    focus: &mut Focus,
    _actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let model = view.model;
    if !matches!(*focus, Focus::Event(_)) {
        state.pinned_focus = focus.node(model);
    }
    let has_focus = state.pinned_focus.is_some() || has_focus_node(focus, model);
    let bucket_count = scrubber_bucket_count(ui.available_width());
    state.ensure_expanded_cache(model, view.scope_work, focus, bucket_count);
    let (rows_len, scoped_total, truncated, counts) = match state.cache.as_ref() {
        Some(c) => (c.rows.len(), c.scoped_total, c.truncated, c.counts),
        None => (0, 0, false, FilterCounts::default()),
    };

    let live_personas = live_scoped_personas(view);
    let live_count = live_personas.len();
    let any_live = live_count > 0;
    let active_filter = state.filter;
    let active_follow_focus = state.follow_focus;
    let active_quiet = state.quiet;

    // Header bar: borderless underline kind tabs + compact right-aligned toggle pair.
    let mut filter_changed = false;
    let known_unfiltered_total = if active_quiet
        && active_filter == KindFilter::All
        && !active_follow_focus
    {
        match view.scope_work {
            None => Some(model.timeline.len()).filter(|&n| n > rows_len),
            Some(wid) => model.work(wid).map(|w| w.events).filter(|&n| n > rows_len),
        }
    } else {
        None
    };
    let count_text: Option<String> = if truncated {
        Some(match known_unfiltered_total {
            Some(total) => format!(
                "latest {} of {}",
                format_count(rows_len as u64),
                format_count(total as u64)
            ),
            None => format!("latest {}+", format_count(rows_len as u64)),
        })
    } else if rows_len != scoped_total {
        Some(format!(
            "{} / {}",
            format_count(rows_len as u64),
            format_count(scoped_total as u64)
        ))
    } else {
        // Avoid repeating `N events` beside `All (N)` and the `Raw Log (N)` dock tab.
        None
    };

    let mut next_filter: Option<KindFilter> = None;
    let mut toggle_focus = false;
    let mut toggle_quiet = false;

    let hdr_w = ui.available_width();
    if hdr_w < 840.0_f32 {
        let ultra_compact = hdr_w < 580.0_f32;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
            if let Some(ref ct) = count_text {
                ui.label(
                    RichText::new(ct)
                        .monospace()
                        .size(10.5_f32)
                        .color(p.muted),
                );
                ui.add_space(4.0_f32);
            }
            for kind in KindFilter::ALL {
                let active = active_filter == kind;
                let cnt = counts.for_kind(kind);
                let tab_lbl = format!("{} ({})", kind.label(), format_count(cnt as u64));
                if underline_tab_btn(ui, &tab_lbl, active, kind.tone(p), p).clicked()
                    && active_filter != kind
                {
                    next_filter = Some(kind);
                }
            }
            ui.add_space(4.0_f32);
            let focus_label = if ultra_compact { "Focus" } else { "Only focus" };
            let quiet_label = if ultra_compact { "Quiet" } else { "Bookkeeping" };
            ui.add_enabled_ui(has_focus, |ui| {
                let active = has_focus && active_follow_focus;
                if inline_toggle_btn(ui, focus_label, active, p.accent, p)
                    .on_hover_text("Filter timeline to events touching the current focus")
                    .clicked()
                {
                    toggle_focus = true;
                }
            });
            if inline_toggle_btn(ui, quiet_label, active_quiet, p.muted, p)
                .on_hover_text("Show appraisal and bootstrap bookkeeping events")
                .clicked()
            {
                toggle_quiet = true;
            }
        });
    } else {
        egui::Sides::new()
            .height(22.0_f32)
            .spacing(8.0_f32)
            .shrink_left()
            .show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                    if let Some(ref ct) = count_text {
                        ui.label(
                            RichText::new(ct)
                                .monospace()
                                .size(10.5_f32)
                                .color(p.muted),
                        );
                        ui.add_space(6.0_f32);
                    }
                    for kind in KindFilter::ALL {
                        let active = active_filter == kind;
                        let cnt = counts.for_kind(kind);
                        let tab_lbl = format!("{} ({})", kind.label(), format_count(cnt as u64));
                        if underline_tab_btn(ui, &tab_lbl, active, kind.tone(p), p).clicked()
                            && active_filter != kind
                        {
                            next_filter = Some(kind);
                        }
                    }
                },
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    if inline_toggle_btn(ui, "Bookkeeping", active_quiet, p.muted, p)
                        .on_hover_text("Show appraisal and bootstrap bookkeeping events")
                        .clicked()
                    {
                        toggle_quiet = true;
                    }
                    ui.add_enabled_ui(has_focus, |ui| {
                        let active = has_focus && active_follow_focus;
                        if inline_toggle_btn(ui, "Only focus", active, p.accent, p)
                            .on_hover_text("Filter timeline to events touching the current focus")
                            .clicked()
                        {
                            toggle_focus = true;
                        }
                    });
                },
            );
    }

    // Quiet 1px hairline grounding the borderless underline filter tabs.
    let (rule_r, _) =
        ui.allocate_exact_size(vec2(ui.available_width().max(16.0_f32), 1.0_f32), Sense::hover());
    ui.painter().line_segment(
        [
            pos2(rule_r.left(), rule_r.center().y),
            pos2(rule_r.right(), rule_r.center().y),
        ],
        Stroke::new(0.75_f32, p.hairline),
    );

    if let Some(kind) = next_filter {
        state.filter = kind;
        filter_changed = true;
    }
    if toggle_focus {
        state.follow_focus = !state.follow_focus;
        filter_changed = true;
    }
    if toggle_quiet {
        state.quiet = !state.quiet;
        filter_changed = true;
    }

    let post_bucket_count = scrubber_bucket_count(ui.available_width());
    if filter_changed || post_bucket_count != bucket_count {
        state.ensure_expanded_cache(model, view.scope_work, focus, post_bucket_count);
    }

    let mut reset_filters = false;
    let mut next_scrub_seq = state.scrub_seq.take();
    // If Focus::Event(seq) changed externally (e.g. from Palette or Drawer), sync list scroll into view.
    let focused_event_seq = match *focus {
        Focus::Event(seq) => Some(seq),
        _ => None,
    };
    if focused_event_seq != state.last_focused_event_seq {
        state.last_focused_event_seq = focused_event_seq;
        if let (Some(seq), Some(cache)) = (focused_event_seq, state.cache.as_ref()) {
            if let Some(pos) = find_row_pos(&model.timeline, &cache.rows, seq) {
                let in_view = state
                    .visible_row_range
                    .is_some_and(|(s, e)| pos >= s && pos < e);
                if !in_view {
                    next_scrub_seq = Some(seq);
                }
            }
        }
    }
    let prev_visible_range = state.visible_row_range;
    let mut next_visible_range: Option<(usize, usize)> = state.visible_row_range;
    let mut clicked_event_seq: Option<i64> = None;
    let mut scrubbed_event_seq: Option<i64> = None;
    let now_unix = stream::frame_unix_secs(ui.ctx());
    let galley_epoch = theme::galley_epoch(ui.ctx());
    let time_col_w = match state.cached_time_col_w {
        Some((epoch, w)) if epoch == galley_epoch => w,
        _ => {
            let w = ui
                .painter()
                .layout_no_wrap(
                    "00:00:00".to_owned(),
                    FontId::monospace(10.0_f32),
                    p.muted,
                )
                .size()
                .x
                .ceil()
                .max(TIMESTAMP_COL_WIDTH);
            state.cached_time_col_w = Some((galley_epoch, w));
            w
        }
    };
    if let Some(cache) = state.cache.as_ref() {
        ui.add_space(4.0_f32);
        let scrubbed_now = scrubber(
            ui,
            view,
            cache,
            state.visible_row_range,
            any_live,
            live_count,
            focus,
            &mut next_scrub_seq,
            p,
            dark,
        );
        if scrubbed_now {
            if let Focus::Event(seq) = *focus {
                scrubbed_event_seq = Some(seq);
            }
            ui.ctx().request_repaint();
        }
        ui.add_space(4.0_f32);

        // Compact pinned "Live now" rows above historical events whenever a persona is live.
        if any_live {
            let pinned_list: Vec<&PersonaNow> = if state.follow_focus {
                let focus_node = state.pinned_focus.as_ref();
                let narrowed: Vec<&PersonaNow> = live_personas
                    .iter()
                    .copied()
                    .filter(|pr| match focus_node {
                        Some(Node::Persona(id)) => pr.id == *id,
                        Some(Node::Work(w)) => pr.work.as_deref() == Some(w.as_str()),
                        _ => true,
                    })
                    .collect();
                if narrowed.is_empty() {
                    live_personas.clone()
                } else {
                    narrowed
                }
            } else {
                live_personas.clone()
            };
            paint_pinned_live_rows(ui, view, &pinned_list, now_unix, focus, p, dark);
            ui.add_space(3.0_f32);
        }

        if cache.rows.is_empty() {
            next_visible_range = None;
            if !any_live {
                ui.horizontal(|ui| {
                    let empty_copy = if model.timeline.is_empty() {
                        "No activity recorded yet."
                    } else if !state.quiet
                        && state.filter == KindFilter::All
                        && !state.follow_focus
                    {
                        "Only bookkeeping events recorded — toggle Bookkeeping to view."
                    } else {
                        "No events match the active filter."
                    };
                    ui.label(RichText::new(empty_copy).size(12.0_f32).color(p.muted));
                    if !model.timeline.is_empty()
                        && (state.filter != KindFilter::All || state.follow_focus)
                    {
                        let reset = ui
                            .add(
                                egui::Button::new(
                                    design::medium("Reset", 11.5_f32)
                                        .color(p.ink_on(p.accent, p.panel)),
                                )
                                .frame(false),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand);
                        if reset.clicked() {
                            reset_filters = true;
                        }
                    }
                });
            }
        } else {
            let scroll_target = next_scrub_seq
                .take()
                .and_then(|seq| find_row_pos(&model.timeline, &cache.rows, seq))
                .map(|idx| (idx.saturating_sub(2) as f32) * (ROW_HEIGHT + ROW_SPACING));
            let show_work = view.scope_work.is_none() && model.works.len() > 1;
            let latest_ts = cache.t_max;
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = ROW_SPACING;
                ui.style_mut().interaction.selectable_labels = false;
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt("stage-timeline-rows")
                    .auto_shrink([false, false]);
                if let Some(offset) = scroll_target {
                    scroll = scroll.vertical_scroll_offset(offset);
                }
                let scroll_out = scroll.show_rows(ui, ROW_HEIGHT, cache.rows.len(), |ui, range| {
                    next_visible_range = Some((range.start, range.end));
                    for idx in range {
                        if let Some(row_item) = cache.rows.get(idx) {
                            if let Some(entry) = model.timeline.get(row_item.timeline_idx) {
                                let paired_pause = row_item
                                    .paired_pause_idx
                                    .and_then(|pi| model.timeline.get(pi))
                                    .map(|arc| arc.as_ref());
                                if row(
                                    ui,
                                    view,
                                    entry,
                                    paired_pause,
                                    &row_item.grouped_indices,
                                    idx,
                                    show_work,
                                    now_unix,
                                    latest_ts,
                                    time_col_w,
                                    focus,
                                    p,
                                    dark,
                                ) {
                                    clicked_event_seq = Some(entry.seq);
                                }
                            }
                        }
                    }
                });
                // Clean bottom scroll fade so partial rows never appear guillotined at viewport floor.
                let vp = scroll_out.inner_rect;
                let hidden_below = scroll_out.state.offset.y + vp.height()
                    < scroll_out.content_size.y - 1.5_f32;
                if hidden_below && vp.is_finite() && vp.is_positive() && vp.height() >= 28.0_f32 {
                    let fade_h = 16.0_f32.min(vp.height() * 0.25_f32);
                    let fade_r = Rect::from_min_max(
                        pos2(vp.left(), vp.bottom() - fade_h),
                        pos2(vp.right(), vp.bottom() + 1.0_f32),
                    );
                    let solid = Color32::from_rgb(p.panel.r(), p.panel.g(), p.panel.b());
                    let fade_painter = ui
                        .painter()
                        .with_clip_rect(ui.clip_rect().intersect(vp.expand(1.0_f32)));
                    design::paint_pooled_mesh(&fade_painter, 4, 2, |mesh| {
                        mesh.colored_vertex(fade_r.left_top(), Color32::TRANSPARENT);
                        mesh.colored_vertex(fade_r.right_top(), Color32::TRANSPARENT);
                        mesh.colored_vertex(fade_r.right_bottom(), solid);
                        mesh.colored_vertex(fade_r.left_bottom(), solid);
                        mesh.add_triangle(0, 1, 2);
                        mesh.add_triangle(0, 2, 3);
                    });
                }
            });
        }
    }
    if let Some(seq) = scrubbed_event_seq {
        state.last_focused_event_seq = Some(seq);
    }
    if let Some(seq) = clicked_event_seq {
        state.last_focused_event_seq = Some(seq);
        ui.ctx().request_repaint();
    }
    if next_visible_range != prev_visible_range {
        super::drawer::request_bounded_convergence_repaint(
            ui.ctx(),
            egui::Id::new("stage-timeline-visible-range-conv"),
        );
    }
    state.visible_row_range = next_visible_range;
    state.scrub_seq = next_scrub_seq;
    if reset_filters {
        state.filter = KindFilter::All;
        state.follow_focus = false;
    }
}

fn underline_tab_btn(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    tone: Color32,
    p: theme::Palette,
) -> egui::Response {
    let active_ink = p.ink_on(tone, p.panel);
    let text = if active {
        design::semibold(label, 11.5_f32)
    } else {
        design::medium(label, 11.5_f32)
    };
    let galley = WidgetText::from(text).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let gsz = galley.size();
    let w = (gsz.x + 12.0_f32).ceil();
    let h = 21.0_f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let hovered = resp.hovered();
    let painter = ui.painter();

    if hovered && !active {
        painter.rect_filled(
            rect.shrink2(vec2(0.0_f32, 1.0_f32)),
            CornerRadius::same(4),
            p.hover.gamma_multiply(0.55_f32),
        );
    }

    let text_col = if active {
        active_ink
    } else if hovered {
        p.text
    } else {
        p.muted
    };
    painter.galley(
        pos2(
            rect.center().x - gsz.x * 0.5_f32,
            rect.center().y - gsz.y * 0.5_f32 - 0.5_f32,
        ),
        galley,
        text_col,
    );

    if active {
        painter.line_segment(
            [
                pos2(rect.left() + 4.0_f32, rect.bottom() - 1.0_f32),
                pos2(rect.right() - 4.0_f32, rect.bottom() - 1.0_f32),
            ],
            Stroke::new(2.0_f32, active_ink),
        );
    }

    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn inline_toggle_btn(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    tone: Color32,
    p: theme::Palette,
) -> egui::Response {
    let active_fill = p.wash(tone);
    let active_ink = p.ink_on(tone, active_fill);
    let label_rt = if active {
        design::semibold(label, 11.0_f32)
    } else {
        design::medium(label, 11.0_f32)
    };
    let galley = WidgetText::from(label_rt).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let gsz = galley.size();
    let dot_space = 13.0_f32;
    let w = (gsz.x + dot_space + 10.0_f32).ceil();
    let h = 20.0_f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let hovered = resp.hovered();
    let painter = ui.painter();

    if active {
        painter.rect_filled(rect, CornerRadius::same(4), active_fill);
    } else if hovered {
        painter.rect_filled(rect, CornerRadius::same(4), p.hover.gamma_multiply(0.55_f32));
    }

    let box_r = Rect::from_center_size(
        pos2(rect.left() + 8.0_f32, rect.center().y),
        vec2(9.0_f32, 9.0_f32),
    );
    if active {
        painter.rect_filled(box_r, CornerRadius::same(2), active_ink);
        let check_col = p.panel;
        painter.line_segment(
            [
                pos2(box_r.left() + 2.0_f32, box_r.center().y + 0.3_f32),
                pos2(box_r.center().x - 0.5_f32, box_r.bottom() - 2.1_f32),
            ],
            Stroke::new(1.3_f32, check_col),
        );
        painter.line_segment(
            [
                pos2(box_r.center().x - 0.5_f32, box_r.bottom() - 2.1_f32),
                pos2(box_r.right() - 1.9_f32, box_r.top() + 2.2_f32),
            ],
            Stroke::new(1.3_f32, check_col),
        );
    } else {
        let box_stroke = if hovered { p.text } else { p.muted };
        painter.rect_stroke(
            box_r,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, box_stroke),
            StrokeKind::Inside,
        );
    }

    let text_col = if active {
        active_ink
    } else if hovered {
        p.text
    } else {
        p.muted
    };
    painter.galley(
        pos2(rect.left() + 16.0_f32, rect.center().y - gsz.y * 0.5_f32),
        galley,
        text_col,
    );

    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn humanize_surface_token(surface: &str) -> Option<&'static str> {
    match surface.trim().to_ascii_lowercase().as_str() {
        "antigravity" => Some("Antigravity"),
        "codex" => Some("Codex"),
        "claude" | "claude_subscription" => Some("Claude"),
        "opencode" => Some("OpenCode"),
        "gemini_cli" => Some("Gemini CLI"),
        "gemini_web_tasks" => Some("Gemini Tasks"),
        "gemini_web_chat" => Some("Gemini Chat"),
        "gemini_web_notebook" => Some("Gemini Notebook"),
        "gemini_web_agent" => Some("Gemini Agent"),
        "browser_envelope" => Some("Browser"),
        _ => None,
    }
}

fn extract_json_str_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let pos = text.find(&needle)?;
    let rest = text[pos + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let val = rest[..end].trim();
    (!val.is_empty()).then_some(val)
}

fn extract_workcell_task_id(e: &Entry) -> Option<&str> {
    if let Some(tid) = e.actor.strip_prefix("workcell:").map(str::trim) {
        if !tid.is_empty() {
            return Some(tid);
        }
    }
    for src in [e.summary.as_str(), e.full_text.as_str()] {
        if let Some(tid) = extract_json_str_field(src, "task_id") {
            return Some(tid);
        }
        if let Some(pos) = src.find("wc_") {
            let tail = &src[pos..];
            let len = tail
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count();
            if len >= 5 {
                return Some(&tail[..len]);
            }
        }
    }
    None
}

struct DelegatedEventMeta {
    surface: Option<String>,
    badge_text: String,
    full_model_tip: Option<String>,
}

fn resolve_delegated_event_meta(model: &StageModel, e: &Entry) -> Option<DelegatedEventMeta> {
    if !e.kind.starts_with("delegated_") {
        return None;
    }
    if let Some(tid) = extract_workcell_task_id(e) {
        let wc: Option<&WorkcellSummary> = (!e.work.is_empty())
            .then(|| {
                model.work(&e.work).and_then(|w| {
                    w.delegated_tasks
                        .iter()
                        .find(|t| t.task_id == tid)
                })
            })
            .flatten()
            .or_else(|| {
                model
                    .active_workcells
                    .iter()
                    .find(|t| t.task_id == tid)
            })
            .or_else(|| {
                model.persona(&e.target).and_then(|pr| {
                    pr.active_workcell
                        .as_ref()
                        .filter(|t| t.task_id == tid)
                        .or_else(|| {
                            pr.recent_workcell
                                .as_ref()
                                .filter(|t| t.task_id == tid)
                        })
                })
            });
        if let Some(wc) = wc {
            let surface_trim = wc.surface_label.trim();
            let raw_surf = wc.surface.trim();
            let surface = if !surface_trim.is_empty() {
                Some(surface_trim.to_owned())
            } else if !raw_surf.is_empty() {
                Some(
                    humanize_surface_token(raw_surf)
                        .unwrap_or(raw_surf)
                        .to_owned(),
                )
            } else {
                None
            };
            let dm = wc.display_model().map(str::trim).filter(|s| !s.is_empty());
            let short_m = dm.map(design::short_model_badge).filter(|s| !s.is_empty());
            let badge_text = match (surface.as_deref(), short_m.as_deref()) {
                (Some(s), Some(m)) => format!("{s} · {m}"),
                (Some(s), None) => s.to_owned(),
                (None, Some(m)) => m.to_owned(),
                (None, None) => wc.badge_label(),
            };
            let mn = wc.model_name.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let mi = wc.model_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let full_model_tip = match (mn, mi) {
                (Some(name), Some(id)) if !name.eq_ignore_ascii_case(id) => {
                    Some(format!("{name} ({id})"))
                }
                (Some(name), _) => Some(name.to_owned()),
                (None, Some(id)) => Some(id.to_owned()),
                (None, None) => dm.map(str::to_owned),
            };
            return Some(DelegatedEventMeta {
                surface,
                badge_text,
                full_model_tip,
            });
        }
    }

    let mut surface: Option<String> = None;
    let mut model_name: Option<String> = None;
    let mut model_id: Option<String> = None;
    for src in [e.full_text.as_str(), e.summary.as_str()] {
        if surface.is_none() {
            if let Some(raw_s) = extract_json_str_field(src, "surface") {
                surface = Some(humanize_surface_token(raw_s).unwrap_or(raw_s).to_owned());
            }
        }
        if model_name.is_none() {
            if let Some(mn) = extract_json_str_field(src, "effective_model_name")
                .or_else(|| extract_json_str_field(src, "model_name"))
            {
                model_name = Some(mn.to_owned());
            }
        }
        if model_id.is_none() {
            if let Some(mid) = extract_json_str_field(src, "effective_model")
                .or_else(|| extract_json_str_field(src, "model_id"))
                .or_else(|| extract_json_str_field(src, "model"))
            {
                model_id = Some(mid.to_owned());
            }
        }
    }
    if surface.is_none() {
        let lower_sum = e.summary.to_ascii_lowercase();
        let lower_full = e.full_text.to_ascii_lowercase();
        for token in [
            "antigravity",
            "codex",
            "claude",
            "opencode",
            "gemini_cli",
            "gemini_web_tasks",
            "gemini_web_chat",
            "gemini_web_notebook",
            "gemini_web_agent",
        ] {
            if lower_sum.contains(token) || lower_full.contains(token) {
                surface = humanize_surface_token(token).map(str::to_owned);
                break;
            }
        }
    }
    let best_model = model_name.as_deref().or(model_id.as_deref());
    let short_m = best_model
        .map(design::short_model_badge)
        .filter(|s| !s.is_empty());
    let badge_text = match (surface.as_deref(), short_m.as_deref()) {
        (Some(s), Some(m)) => format!("{s} · {m}"),
        (Some(s), None) => s.to_owned(),
        (None, Some(m)) => m.to_owned(),
        (None, None) => return None,
    };
    let full_model_tip = match (model_name.as_deref(), model_id.as_deref()) {
        (Some(name), Some(id)) if !name.eq_ignore_ascii_case(id) => {
            Some(format!("{name} ({id})"))
        }
        (Some(name), _) => Some(name.to_owned()),
        (None, Some(id)) => Some(id.to_owned()),
        (None, None) => None,
    };
    Some(DelegatedEventMeta {
        surface,
        badge_text,
        full_model_tip,
    })
}

fn entry_hover_tip(
    view: &View,
    e: &Entry,
    paired_pause: Option<&Entry>,
    grouped_indices: &[usize],
) -> String {
    let who = view.model.label(&e.actor);
    let recipient_ids = if grouped_indices.is_empty() {
        Vec::new()
    } else {
        grouped_recipient_ids(&view.model.timeline, e, grouped_indices)
    };
    let target = if recipient_ids.len() >= 2 {
        format!(
            " {}",
            format_grouped_target_label(view.model, e, &recipient_ids)
        )
    } else if e.kind == "user_message" && e.target == "*" {
        " → Everyone".to_owned()
    } else if !e.target.is_empty() && e.target != e.actor && e.target != "*" {
        format!(" → {}", view.model.label(&e.target))
    } else {
        String::new()
    };
    let sanitized = format_entry_summary(view, e);
    let body = document::excerpt(&sanitized, 280);
    let seq_label = if grouped_indices.is_empty() {
        format!("#{}", e.seq)
    } else {
        format!("#{} (+{})", e.seq, grouped_indices.len())
    };
    let mut tip = format!("{seq_label} · {} UTC · {who}{target}", clock_hms(e.created));
    if recipient_ids.len() >= 2 {
        let names: Vec<&str> = recipient_ids
            .iter()
            .map(|id| view.model.label(id))
            .collect();
        tip.push_str(&format!("\nRecipients: {}", names.join(", ")));
    }
    tip.push_str(&format!("\n{body}"));
    if let Some(dm) = resolve_delegated_event_meta(view.model, e) {
        match (dm.surface.as_deref(), dm.full_model_tip.as_deref()) {
            (Some(s), Some(m)) => tip.push_str(&format!("\nACP Workcell: {s} · {m}")),
            (Some(s), None) => tip.push_str(&format!("\nACP Workcell: {s}")),
            (None, Some(m)) => tip.push_str(&format!("\nACP Model: {m}")),
            (None, None) => {}
        }
    }
    if is_local_cancellation_entry(e) {
        tip.push_str(&format!(
            "\nProtocol event: {} (aborted locally while paused)",
            e.kind
        ));
    }
    if let Some(pause) = paired_pause {
        tip.push_str(&format!(
            "\nAlso paused persona (#{} · control changed)",
            pause.seq
        ));
    }
    tip
}

struct Bucket {
    count: usize,
    error_count: usize,
    has_compass: bool,
    latest_idx: Option<usize>,
    latest_error_idx: Option<usize>,
    dominant_actor: Option<String>,
    is_gap_break: bool,
    gap_secs: i64,
}

fn is_background_actor(actor: &str) -> bool {
    matches!(actor, "" | "User" | "user" | "*" | "runtime" | "system" | "System")
}

fn pick_dominant_actor(actors: &[(&str, usize)]) -> Option<String> {
    actors
        .iter()
        .max_by_key(|(actor, count)| (usize::from(!is_background_actor(actor)), *count))
        .map(|(actor, _)| (*actor).to_owned())
}

fn format_gap_duration(secs: i64) -> String {
    let s = secs.max(0);
    if s >= 86_400 {
        let d = s / 86_400;
        let h = (s % 86_400) / 3_600;
        if h > 0 {
            format!("{d}d {h}h")
        } else {
            format!("{d}d")
        }
    } else if s >= 3_600 {
        let h = s / 3_600;
        let m = (s % 3_600) / 60;
        if m > 0 {
            format!("{h}h {m}m")
        } else {
            format!("{h}h")
        }
    } else {
        format!("{}m", (s / 60).max(1))
    }
}

/// Adaptive burst-compressed bucketing: detects distant idle gaps between active sessions
/// (≥ 10 min and ≥ 12% of total span), compresses each idle gap into a single subtle break
/// slot, and distributes the remaining buckets proportionally across active bursts so live
/// sessions fill the scrubber bar cleanly instead of bunching at one edge.
fn build_adaptive_buckets(
    timeline: &Timeline,
    rows_newest_first: &[TimelineRow],
    n_buckets: usize,
) -> (Vec<Bucket>, Vec<u16>) {
    let total = rows_newest_first.len();
    if total == 0 || n_buckets == 0 {
        return (Vec::new(), Vec::new());
    }

    // Chronological oldest → newest entries: `(row_idx_in_rows, timeline_idx, created, entry)`
    let mut chron: Vec<(usize, usize, i64, &Entry)> = Vec::with_capacity(total);
    for (row_idx, row_item) in rows_newest_first.iter().enumerate().rev() {
        let timeline_idx = row_item.timeline_idx;
        if let Some(entry) = timeline.get(timeline_idx) {
            chron.push((row_idx, timeline_idx, entry.created, entry.as_ref()));
        }
    }
    if chron.is_empty() {
        return (Vec::new(), vec![0u16; total]);
    }

    let t_first = chron.first().map_or(0, |c| c.2);
    let t_last = chron.last().map_or(0, |c| c.2);
    let total_span = (t_last - t_first).max(0);

    // Detect session idle gaps worthy of compression.
    let mut break_candidates: Vec<(usize, i64)> = Vec::new();
    if total_span > 0 && chron.len() >= 2 && n_buckets >= 6 {
        let span_f = total_span as f64;
        for i in 1..chron.len() {
            let dt = (chron[i].2 - chron[i - 1].2).max(0);
            if dt >= 600 && (dt as f64) >= span_f * 0.12_f64 {
                break_candidates.push((i, dt));
            }
        }
    }
    let max_breaks = (n_buckets / 6).min(6);
    if break_candidates.len() > max_breaks {
        break_candidates.sort_by_key(|&(_, dt)| std::cmp::Reverse(dt));
        break_candidates.truncate(max_breaks);
    }
    break_candidates.sort_by_key(|(idx, _)| *idx);

    // Build bursts: `(chron_start, chron_end, gap_after_secs)`
    let mut bursts: Vec<(usize, usize, i64)> = Vec::with_capacity(break_candidates.len() + 1);
    let mut seg_start = 0usize;
    for (split_idx, gap_secs) in break_candidates {
        if split_idx > seg_start {
            bursts.push((seg_start, split_idx, gap_secs));
            seg_start = split_idx;
        }
    }
    if seg_start < chron.len() {
        bursts.push((seg_start, chron.len(), 0));
    }

    let n_breaks = bursts.len().saturating_sub(1);
    let active_buckets = n_buckets.saturating_sub(n_breaks);
    if bursts.len() > active_buckets || active_buckets == 0 {
        bursts.clear();
        bursts.push((0, chron.len(), 0));
    }
    let n_breaks = bursts.len().saturating_sub(1);
    let active_buckets = n_buckets.saturating_sub(n_breaks).max(1);

    // Allocate integer bucket slots to each burst proportional to sqrt(count) + log(duration).
    let weights: Vec<f64> = bursts
        .iter()
        .map(|&(s, e, _)| {
            let cnt = (e - s).max(1) as f64;
            let dur = (chron[e - 1].2 - chron[s].2).max(0) as f64;
            cnt.sqrt() + (dur / 60.0_f64).ln_1p() * 0.65_f64 + 1.0_f64
        })
        .collect();
    let total_w: f64 = weights.iter().sum::<f64>().max(1.0_f64);
    let mut alloc: Vec<usize> = vec![1usize; bursts.len()];
    let extra = active_buckets.saturating_sub(bursts.len());
    if extra > 0 {
        let mut remainders: Vec<(usize, f64)> = Vec::with_capacity(bursts.len());
        let mut assigned = 0usize;
        for (i, &w) in weights.iter().enumerate() {
            let exact = (w / total_w) * extra as f64;
            let whole = exact.floor() as usize;
            alloc[i] += whole;
            assigned += whole;
            remainders.push((i, exact - whole as f64));
        }
        remainders.sort_by(|a, b| b.1.total_cmp(&a.1));
        for &(i, _) in remainders.iter().take(extra.saturating_sub(assigned)) {
            alloc[i] += 1;
        }
    }

    let actual_slots: usize = alloc.iter().sum::<usize>() + n_breaks;
    let mut counts = vec![0usize; actual_slots];
    let mut err_counts = vec![0usize; actual_slots];
    let mut compass_flags = vec![false; actual_slots];
    let mut latest: Vec<Option<usize>> = vec![None; actual_slots];
    let mut latest_err: Vec<Option<usize>> = vec![None; actual_slots];
    let mut actors: Vec<Vec<(&str, usize)>> = vec![Vec::new(); actual_slots];
    let mut gap_break_secs: Vec<Option<i64>> = vec![None; actual_slots];
    let mut row_bucket: Vec<u16> = vec![0u16; total];

    let mut slot_cursor = 0usize;
    for (bi, &(s, e, gap_after)) in bursts.iter().enumerate() {
        let b_slots = alloc[bi].max(1);
        let b_tmin = chron[s].2;
        let b_tmax = chron[e - 1].2;
        let b_span = (b_tmax as i128 - b_tmin as i128) as f64;
        let b_len = e - s;
        for (local_i, &(row_idx, timeline_idx, created, entry)) in chron[s..e].iter().enumerate() {
            let local_slot = if b_slots <= 1 {
                0
            } else if b_span > 0.0 {
                let frac = (((created as i128 - b_tmin as i128) as f64) / b_span).clamp(0.0, 1.0);
                ((frac * b_slots as f64).floor() as usize).min(b_slots - 1)
            } else if b_len > 1 {
                ((local_i * b_slots) / b_len).min(b_slots - 1)
            } else {
                b_slots / 2
            };
            let bucket_idx = (slot_cursor + local_slot).min(actual_slots.saturating_sub(1));
            counts[bucket_idx] += 1;
            latest[bucket_idx] = Some(timeline_idx);
            if entry.kind == "model_changed" {
                compass_flags[bucket_idx] = true;
            }
            if is_error_entry(entry) {
                err_counts[bucket_idx] += 1;
                latest_err[bucket_idx] = Some(timeline_idx);
            }
            let actor = entry.actor.as_str();
            let bucket_actors = &mut actors[bucket_idx];
            if let Some((_, count)) = bucket_actors.iter_mut().find(|(a, _)| *a == actor) {
                *count += 1;
            } else {
                bucket_actors.push((actor, 1));
            }
            if row_idx < row_bucket.len() {
                row_bucket[row_idx] = bucket_idx as u16;
            }
        }
        slot_cursor += b_slots;
        if bi + 1 < bursts.len() && slot_cursor < actual_slots {
            gap_break_secs[slot_cursor] = Some(gap_after);
            slot_cursor += 1;
        }
    }

    let buckets = (0..actual_slots)
        .map(|i| {
            if let Some(gap) = gap_break_secs[i] {
                Bucket {
                    count: 0,
                    error_count: 0,
                    has_compass: false,
                    latest_idx: None,
                    latest_error_idx: None,
                    dominant_actor: None,
                    is_gap_break: true,
                    gap_secs: gap,
                }
            } else {
                Bucket {
                    count: counts[i],
                    error_count: err_counts[i],
                    has_compass: compass_flags[i],
                    latest_idx: latest[i],
                    latest_error_idx: latest_err[i],
                    dominant_actor: pick_dominant_actor(&actors[i]),
                    is_gap_break: false,
                    gap_secs: 0,
                }
            }
        })
        .collect();

    (buckets, row_bucket)
}

fn focused_bucket_index(
    timeline: &Timeline,
    cache: &ExpandedCache,
    focused_seq: Option<i64>,
) -> Option<usize> {
    let seq = focused_seq?;
    let pos = find_row_pos(timeline, &cache.rows, seq)?;
    cache.row_bucket.get(pos).map(|&b| usize::from(b))
}

fn nearest_non_empty(buckets: &[Bucket], idx: usize) -> Option<usize> {
    if buckets.get(idx).is_some_and(|b| b.count > 0) {
        return Some(idx);
    }
    for offset in 1..buckets.len() {
        if let Some(right) = idx.checked_add(offset) {
            if buckets.get(right).is_some_and(|b| b.count > 0) {
                return Some(right);
            }
        }
        if let Some(left) = idx.checked_sub(offset) {
            if buckets.get(left).is_some_and(|b| b.count > 0) {
                return Some(left);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn scrubber(
    ui: &mut egui::Ui,
    view: &View,
    cache: &ExpandedCache,
    visible_row_range: Option<(usize, usize)>,
    any_live: bool,
    live_count: usize,
    focus: &mut Focus,
    scrub_seq: &mut Option<i64>,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let width = ui.available_width().max(64.0_f32);
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(width, 22.0_f32),
        egui::Sense::click_and_drag(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), p.plinth);
    let border_col = if any_live {
        p.hairline.lerp_to_gamma(p.ink_on(TEAL, p.plinth), 0.32_f32)
    } else {
        p.hairline
    };
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(0.75_f32, border_col),
        StrokeKind::Inside,
    );

    let show_edge_times =
        !cache.rows.is_empty() && cache.t_min > 0 && cache.t_max > 0 && width >= 260.0_f32;
    let left_pad = if show_edge_times { 42.0_f32 } else { 4.0_f32 };
    let right_pad = if any_live && width >= 200.0_f32 {
        48.0_f32
    } else if any_live {
        16.0_f32
    } else if show_edge_times {
        42.0_f32
    } else {
        4.0_f32
    };
    let inner = Rect::from_min_max(
        Pos2::new(rect.left() + left_pad, rect.top() + 3.0_f32),
        Pos2::new(
            (rect.right() - right_pad).max(rect.left() + left_pad + 1.0_f32),
            rect.bottom() - 3.0_f32,
        ),
    );
    let time_col = p.muted;
    let time_font = FontId::monospace(9.5_f32);
    if show_edge_times {
        painter.text(
            Pos2::new(rect.left() + 5.0_f32, rect.center().y),
            egui::Align2::LEFT_CENTER,
            clock(cache.t_min),
            time_font.clone(),
            time_col,
        );
    }

    if any_live {
        let t = ui.input(|i| i.time);
        let breath = 0.45_f32 + 0.55_f32 * (((t * 3.6_f64).sin() as f32) * 0.5_f32 + 0.5_f32);
        let teal_ink = p.ink_on(TEAL, p.plinth);
        let cy = rect.center().y;
        // Pulsing teal beacon at the right edge of the scrubber
        if width >= 200.0_f32 {
            let dot_c = pos2(rect.right() - 38.0_f32, cy);
            painter.circle_filled(dot_c, 4.6_f32, teal_ink.gamma_multiply(0.24_f32 * breath));
            painter.circle_filled(dot_c, 2.4_f32, teal_ink);
            painter.text(
                pos2(rect.right() - 6.0_f32, cy),
                egui::Align2::RIGHT_CENTER,
                "LIVE",
                FontId::monospace(9.0_f32),
                teal_ink,
            );
            // Glowing live edge hairline at the right boundary of the trough
            painter.line_segment(
                [
                    pos2(inner.right() + 2.0_f32, rect.top() + 3.0_f32),
                    pos2(inner.right() + 2.0_f32, rect.bottom() - 3.0_f32),
                ],
                Stroke::new(1.5_f32, teal_ink.gamma_multiply(0.45_f32 + 0.50_f32 * breath)),
            );
        } else {
            let dot_c = pos2(rect.right() - 8.0_f32, cy);
            painter.circle_filled(dot_c, 4.4_f32, teal_ink.gamma_multiply(0.24_f32 * breath));
            painter.circle_filled(dot_c, 2.3_f32, teal_ink);
        }
    } else if show_edge_times {
        painter.text(
            Pos2::new(rect.right() - 5.0_f32, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            clock(cache.t_max),
            time_font,
            time_col,
        );
    }

    if cache.rows.is_empty() || cache.buckets.is_empty() || inner.width() <= 4.0_f32 {
        painter.line_segment(
            [
                Pos2::new(inner.left(), inner.center().y),
                Pos2::new(inner.right(), inner.center().y),
            ],
            Stroke::new(0.75_f32, p.hairline),
        );
        if any_live {
            resp.on_hover_ui(move |ui| {
                ui.label(format!(
                    "{live_count} {} streaming live right now",
                    if live_count == 1 { "persona" } else { "personas" }
                ));
            });
        }
        return false;
    }

    let buckets = &cache.buckets;
    let n_buckets = buckets.len();
    let focused_seq = match *focus {
        Focus::Event(seq) => Some(seq),
        _ => None,
    };
    let focused_bucket = focused_bucket_index(&view.model.timeline, cache, focused_seq);
    let max_count = buckets.iter().map(|b| b.count).max().unwrap_or(1).max(1);
    let slot_w = inner.width() / n_buckets as f32;
    let gap = if slot_w >= 4.5_f32 { 1.5_f32 } else { 0.75_f32 };
    let bar_w = (slot_w - gap).max(1.5_f32);

    let pointer_bucket = resp
        .hover_pos()
        .or_else(|| resp.interact_pointer_pos())
        .map(|pos| {
            let rel = ((pos.x - inner.left()) / inner.width().max(1.0_f32)).clamp(0.0_f32, 0.9999_f32);
            ((rel * n_buckets as f32).floor() as usize).min(n_buckets.saturating_sub(1))
        });
    let hovered_gap = pointer_bucket.filter(|&idx| buckets.get(idx).is_some_and(|b| b.is_gap_break));
    let hovered_target = pointer_bucket.and_then(|idx| nearest_non_empty(buckets, idx));

    // Visible-rows viewport bracket(s) split around `//` idle-gap breaks so compressed
    // gap markers NEVER sit inside a selection bracket or overlap bars.
    let mut top_visible_bucket: Option<usize> = None;
    if let Some((r_start, r_end)) = visible_row_range {
        let len = cache.row_bucket.len();
        if len > 0 && r_start < len {
            top_visible_bucket = Some(usize::from(cache.row_bucket[r_start]));
            let end_clamped = r_end.min(len);
            if end_clamped > r_start && (r_start > 0 || end_clamped < len) {
                let mut b_min = usize::MAX;
                let mut b_max = 0usize;
                for &b in &cache.row_bucket[r_start..end_clamped] {
                    let bu = usize::from(b);
                    if buckets.get(bu).is_some_and(|bk| !bk.is_gap_break) {
                        b_min = b_min.min(bu);
                        b_max = b_max.max(bu);
                    }
                }
                if b_min <= b_max && b_max < n_buckets {
                    let vp_fill = p
                        .text
                        .gamma_multiply(if dark { 0.085_f32 } else { 0.065_f32 });
                    let vp_stroke = p.muted.gamma_multiply(if dark { 0.55_f32 } else { 0.48_f32 });
                    let mut seg_start: Option<usize> = None;
                    for (offset, bucket) in buckets[b_min..=b_max].iter().enumerate() {
                        let b_idx = b_min + offset;
                        let is_gap = bucket.is_gap_break;
                        if !is_gap && seg_start.is_none() {
                            seg_start = Some(b_idx);
                        }
                        let end_seg = if let Some(s) = seg_start {
                            if is_gap {
                                Some((s, b_idx.saturating_sub(1)))
                            } else if b_idx == b_max {
                                Some((s, b_idx))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some((s, e)) = end_seg {
                            seg_start = None;
                            if s <= e {
                                let vx0 = inner.left() + s as f32 * slot_w;
                                let vx1 = (inner.left() + (e + 1) as f32 * slot_w)
                                    .max(vx0 + 4.0_f32)
                                    .min(inner.right());
                                let vp_rect = Rect::from_min_max(
                                    Pos2::new(vx0, rect.top() + 1.0_f32),
                                    Pos2::new(vx1, rect.bottom() - 1.0_f32),
                                );
                                painter.rect_filled(vp_rect, CornerRadius::same(2), vp_fill);
                                painter.rect_stroke(
                                    vp_rect,
                                    CornerRadius::same(2),
                                    Stroke::new(0.85_f32, vp_stroke),
                                    StrokeKind::Inside,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // Faint bottom calibration line across the trough.
    painter.line_segment(
        [
            Pos2::new(inner.left(), inner.bottom() - 0.5_f32),
            Pos2::new(inner.right(), inner.bottom() - 0.5_f32),
        ],
        Stroke::new(0.5_f32, p.hairline),
    );

    let accent_tick = p.ink_on(p.accent, p.plinth);
    let coral_ink = p.ink_on(CORAL, p.plinth);
    let compass_ink = p.ink_on(p.purple, p.plinth);
    for (i, b) in buckets.iter().enumerate() {
        let slot_left = inner.left() + i as f32 * slot_w;
        let slot_rect = Rect::from_min_max(
            Pos2::new(slot_left, rect.top() + 1.0_f32),
            Pos2::new(slot_left + slot_w, rect.bottom() - 1.0_f32),
        );
        let contains_focused = focused_bucket == Some(i);

        if b.is_gap_break {
            // Subtle idle-gap compression break (`//` diagonal pair) kept cleanly inside its own slot
            let cx = slot_rect.center().x;
            let break_col = if hovered_gap == Some(i) {
                p.text.gamma_multiply(0.75_f32)
            } else {
                p.muted.gamma_multiply(0.42_f32)
            };
            let slant = (slot_w * 0.16_f32).clamp(0.8_f32, 1.4_f32);
            let pair_off = (slot_w * 0.18_f32).clamp(1.0_f32, 1.5_f32);
            let top_y = inner.top() + 2.5_f32;
            let bot_y = inner.bottom() - 2.0_f32;
            painter.line_segment(
                [
                    Pos2::new(cx - pair_off + slant, top_y),
                    Pos2::new(cx - pair_off - slant, bot_y),
                ],
                Stroke::new(0.85_f32, break_col),
            );
            painter.line_segment(
                [
                    Pos2::new(cx + pair_off + slant, top_y),
                    Pos2::new(cx + pair_off - slant, bot_y),
                ],
                Stroke::new(0.85_f32, break_col),
            );
            continue;
        }

        if contains_focused {
            painter.rect_filled(
                slot_rect,
                CornerRadius::same(2),
                p.accent.gamma_multiply(if dark { 0.24_f32 } else { 0.18_f32 }),
            );
        } else if hovered_target == Some(i) && hovered_gap.is_none() {
            painter.rect_filled(
                slot_rect,
                CornerRadius::same(2),
                p.text.gamma_multiply(if dark { 0.10_f32 } else { 0.08_f32 }),
            );
        }

        if b.count > 0 {
            let frac = (b.count as f32 / max_count as f32).powf(0.72_f32);
            let bar_h = 3.0_f32 + (inner.height() - 3.5_f32) * frac;
            let x0 = slot_left + (slot_w - bar_w) * 0.5_f32;
            let bar_rect = Rect::from_min_max(
                Pos2::new(x0, inner.bottom() - bar_h),
                Pos2::new(x0 + bar_w, inner.bottom()),
            );
            let is_lit = contains_focused || (hovered_target == Some(i) && hovered_gap.is_none());
            let dim = if is_lit {
                1.0_f32
            } else if dark {
                0.82_f32
            } else {
                0.88_f32
            };

            if b.error_count >= b.count {
                painter.rect_filled(bar_rect, CornerRadius::same(1), coral_ink.gamma_multiply(dim));
            } else {
                let raw = b
                    .dominant_actor
                    .as_deref()
                    .map_or(p.accent, |actor| actor_color(view, actor, p));
                let base = p.ink_on(raw, p.plinth);
                painter.rect_filled(bar_rect, CornerRadius::same(1), base.gamma_multiply(dim));
                if b.error_count > 0 {
                    // Coral error/rejection band at the top of the bar — never hidden under gray runtime!
                    let err_frac = (b.error_count as f32 / b.count as f32).clamp(0.0_f32, 1.0_f32);
                    let err_h = (bar_h * err_frac).max(3.0_f32).min(bar_h);
                    let err_rect = Rect::from_min_max(
                        Pos2::new(x0, bar_rect.top()),
                        Pos2::new(x0 + bar_w, bar_rect.top() + err_h),
                    );
                    painter.rect_filled(err_rect, CornerRadius::same(1), coral_ink);
                }
            }

            if b.error_count > 0 {
                // Bright top-edge coral alert tick so errors are scannable at a glance.
                let cx = slot_rect.center().x;
                painter.line_segment(
                    [
                        Pos2::new(cx, rect.top() + 1.0_f32),
                        Pos2::new(cx, rect.top() + 3.5_f32),
                    ],
                    Stroke::new(bar_w.clamp(1.6_f32, 2.8_f32), coral_ink),
                );
            } else if b.has_compass {
                // Amethyst compass jewel pip highlighting character epoch transitions.
                let cx = slot_rect.center().x;
                painter.circle_filled(Pos2::new(cx, rect.top() + 2.6_f32), 2.1_f32, compass_ink);
            }
        }

        if top_visible_bucket == Some(i) && !contains_focused {
            let cx = slot_rect.center().x;
            painter.line_segment(
                [
                    Pos2::new(cx, rect.top() + 1.0_f32),
                    Pos2::new(cx, rect.top() + 3.2_f32),
                ],
                Stroke::new(1.5_f32, p.text.gamma_multiply(0.55_f32)),
            );
        }

        if contains_focused {
            let cx = slot_rect.center().x;
            painter.line_segment(
                [
                    Pos2::new(cx, rect.top() + 1.0_f32),
                    Pos2::new(cx, rect.top() + 4.5_f32),
                ],
                Stroke::new(2.0_f32, accent_tick),
            );
            painter.line_segment(
                [
                    Pos2::new(cx, rect.bottom() - 3.0_f32),
                    Pos2::new(cx, rect.bottom() - 1.0_f32),
                ],
                Stroke::new(2.0_f32, accent_tick),
            );
        }
    }

    let mut scrubbed = false;
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() || resp.dragged() {
        if let Some(target_idx) = hovered_target {
            if let Some(b) = buckets.get(target_idx) {
                let pick_idx = if resp.dragged() {
                    b.latest_idx
                } else {
                    b.latest_error_idx.or(b.latest_idx)
                };
                if let Some(latest) = pick_idx.and_then(|idx| view.model.timeline.get(idx)) {
                    *focus = Focus::Event(latest.seq);
                    *scrub_seq = Some(latest.seq);
                    scrubbed = true;
                }
            }
        }
    }

    if let Some(gap_idx) = hovered_gap {
        if let Some(b) = buckets.get(gap_idx) {
            let gap_txt = format_gap_duration(b.gap_secs);
            resp.on_hover_ui(move |ui| {
                ui.label(format!("Idle gap · {gap_txt} compressed between sessions"));
            });
        }
    } else if let Some(b) = hovered_target.and_then(|target_idx| buckets.get(target_idx)) {
        if let Some(latest) = b.latest_idx.and_then(|idx| view.model.timeline.get(idx)) {
            let count = b.count;
            let err_count = b.error_count;
            let has_compass = b.has_compass;
            resp.on_hover_ui(move |ui| {
                let count_word = if count == 1 { "event" } else { "events" };
                let who = view.model.label(&latest.actor);
                let clean_sum = format_entry_summary(view, latest);
                let sum = document::excerpt(&clean_sum, 68);
                let tone = actor_color(view, &latest.actor, p);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    ui.label(
                        RichText::new(format!("{} UTC", clock_hms(latest.created)))
                            .monospace()
                            .size(11.0_f32)
                            .color(p.muted),
                    );
                    ui.label(
                        RichText::new(format!("· {} {count_word}", format_count(count as u64)))
                            .size(11.5_f32)
                            .color(p.muted),
                    );
                    if err_count > 0 {
                        let ew = if err_count == 1 { "error" } else { "errors" };
                        ui.label(
                            design::semibold(format!("· {err_count} {ew}"), 11.5_f32)
                                .color(p.ink(CORAL)),
                        );
                    }
                    if has_compass {
                        ui.label(
                            design::semibold("· Compass epoch", 11.5_f32).color(p.ink(p.purple)),
                        );
                    }
                    ui.label(RichText::new("·").size(11.5_f32).color(p.muted));
                    ui.label(design::semibold(who, 11.5_f32).color(p.ink(tone)));
                    ui.label(
                        RichText::new(format!("— {sum}"))
                            .size(11.5_f32)
                            .color(p.text),
                    );
                });
            });
        }
    }
    scrubbed
}

fn work_pill_tone(work_id: &str, p: theme::Palette) -> Color32 {
    let mut hash = 0x811c_9dc5_u32;
    for &b in work_id.as_bytes() {
        hash = (hash ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    let palette = [
        p.blue,
        TEAL,
        PURPLE,
        p.amber,
        theme::GREEN,
        INDIGO,
        Color32::from_rgb(219, 134, 158),
        p.accent,
    ];
    palette[(hash as usize) % palette.len()]
}

#[allow(clippy::too_many_arguments)]
fn row(
    ui: &mut egui::Ui,
    view: &View,
    e: &Entry,
    paired_pause: Option<&Entry>,
    grouped_indices: &[usize],
    row_idx: usize,
    show_work: bool,
    now_unix: i64,
    latest_ts: i64,
    time_col_w: f32,
    focus: &mut Focus,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let model = view.model;
    let selected = *focus == Focus::Event(e.seq)
        || paired_pause.is_some_and(|pause| *focus == Focus::Event(pause.seq))
        || grouped_indices.iter().any(|&idx| {
            model
                .timeline
                .get(idx)
                .is_some_and(|ge| *focus == Focus::Event(ge.seq))
        });
    let zebra_bg = p
        .panel
        .lerp_to_gamma(p.header, if dark { 0.32_f32 } else { 0.28_f32 });
    let base_bg = if selected {
        p.selection
    } else if row_idx % 2 == 1 {
        zebra_bg
    } else {
        p.panel
    };

    let row_w = ui.available_width().max(120.0_f32);
    let bg_slot = ui.painter().add(Shape::Noop);
    let row_resp = ui
        .allocate_ui_with_layout(
            vec2(row_w, ROW_HEIGHT),
            egui::Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(row_w);
                ui.set_min_height(ROW_HEIGHT);
                ui.set_max_height(ROW_HEIGHT);
                egui::Sides::new()
                    .height(ROW_HEIGHT)
                    .spacing(6.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            ui.add_space(3.0_f32);

                            // HH:MM:SS mono clock for recent events (HH:MM for older historical rows),
                            // right-aligned inside a compact fixed-width slot so every event tag aligns vertically.
                            let time_str = format_event_time(e.created, now_unix, latest_ts);
                            let time_col = if selected {
                                p.ink_on(p.muted, base_bg)
                            } else {
                                p.muted
                            };
                            let time_g = WidgetText::from(
                                RichText::new(&time_str)
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(time_col),
                            )
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Small,
                            );
                            let tsz = time_g.size();
                            let (tr, _) =
                                ui.allocate_exact_size(vec2(time_col_w, ROW_HEIGHT), Sense::hover());
                            let tx = (tr.right() - tsz.x).max(tr.left());
                            ui.painter()
                                .with_clip_rect(ui.clip_rect().intersect(tr))
                                .galley(pos2(tx, tr.center().y - tsz.y * 0.5_f32), time_g, time_col);

                            // Compact borderless monospace event tag (content-fit >= 44px, zero duplicate dot).
                            let (kind_label, kind_tone) = kind_tag(e, p);
                            if e.kind == "model_changed" {
                                mini_pill(ui, kind_label, kind_tone, p, dark);
                            } else {
                                paint_event_tag(
                                    ui,
                                    kind_label,
                                    kind_tone,
                                    EVENT_TAG_WIDTH,
                                    base_bg,
                                    p,
                                );
                            }
                            if paired_pause.is_some() {
                                mini_pill(ui, "PAUSED", p.amber, p, dark);
                            }

                            // Colored 5.5px actor dot + semibold Actor (+ optional → Target).
                            let delegated_meta = resolve_delegated_event_meta(model, e);
                            let is_workcell_actor = e.actor.starts_with("workcell:");
                            let raw_actor = if is_workcell_actor {
                                TEAL
                            } else {
                                actor_color(view, &e.actor, p)
                            };
                            let ink_actor = p.ink_on(raw_actor, base_bg);
                            paint_dot(ui, ink_actor, 5.5_f32);
                            let actor_display = if is_workcell_actor {
                                delegated_meta
                                    .as_ref()
                                    .and_then(|dm| dm.surface.as_deref())
                                    .unwrap_or("Workcell")
                            } else {
                                model.label(&e.actor)
                            };
                            ui.label(
                                design::semibold(actor_display, 12.0_f32).color(ink_actor),
                            );
                            if !grouped_indices.is_empty() {
                                let recipient_ids =
                                    grouped_recipient_ids(&model.timeline, e, grouped_indices);
                                if recipient_ids.len() >= 2 {
                                    let target_lbl =
                                        format_grouped_target_label(model, e, &recipient_ids);
                                    ui.label(
                                        design::semibold(target_lbl, 11.5_f32)
                                            .color(p.ink_on(p.accent, base_bg)),
                                    );
                                } else if (e.kind == "user_message" && e.target == "*")
                                    || (!e.target.is_empty()
                                        && e.target != e.actor
                                        && e.target != "*")
                                {
                                    paint_target_label(ui, view, &e.target, base_bg, time_col, p);
                                }
                            } else if (e.kind == "user_message" && e.target == "*")
                                || (!e.target.is_empty()
                                    && e.target != e.actor
                                    && e.target != "*")
                            {
                                paint_target_label(ui, view, &e.target, base_bg, time_col, p);
                            }
                            if let Some(ref dm) = delegated_meta {
                                mini_pill(ui, &dm.badge_text, TEAL, p, dark);
                            }

                            // Crisp Markdown-stripped truncated summary.
                            let is_local_cancel = is_local_cancellation_entry(e);
                            let summary_color = if selected {
                                p.text
                            } else if e.kind == "model_changed" {
                                p.ink_on(p.purple, base_bg)
                            } else if is_local_cancel {
                                p.ink_on(muted_amber_tone(p), base_bg)
                            } else if is_error_entry(e) {
                                p.ink_on(CORAL, base_bg)
                            } else {
                                p.text.lerp_to_gamma(p.muted, 0.25_f32)
                            };
                            let sanitized_summary = format_entry_summary(view, e);
                            let clean_summary = document::excerpt(&sanitized_summary, 240);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&clean_summary)
                                        .size(12.0_f32)
                                        .color(summary_color),
                                )
                                .truncate(),
                            );
                        },
                        |ui| {
                            // Right-aligned work tag ONLY when unscoped across multiple works so messages stay aligned!
                            if show_work && !e.work.is_empty() {
                                ui.add_space(4.0_f32);
                                let work_label = clip(model.work_title(&e.work), 20);
                                let work_tone = work_pill_tone(&e.work, p);
                                mini_pill(ui, &work_label, work_tone, p, dark);
                            }
                        },
                    );
            },
        )
        .response;
    let resp = ui
        .interact(
            row_resp.rect,
            ui.id().with(("timeline-row", e.seq, row_idx)),
            egui::Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            ui.label(entry_hover_tip(view, e, paired_pause, grouped_indices));
        });

    let hovered = resp.hovered();
    if selected {
        let accent_bar = Rect::from_min_max(
            Pos2::new(resp.rect.left(), resp.rect.top() + 2.0_f32),
            Pos2::new(resp.rect.left() + 2.5_f32, resp.rect.bottom() - 2.0_f32),
        );
        ui.painter().set(
            bg_slot,
            Shape::Vec(vec![
                egui::epaint::RectShape::filled(resp.rect, CornerRadius::same(4), p.selection)
                    .into(),
                egui::epaint::RectShape::stroke(
                    resp.rect,
                    CornerRadius::same(4),
                    Stroke::new(0.75_f32, p.accent.gamma_multiply(0.55_f32)),
                    StrokeKind::Inside,
                )
                .into(),
                egui::epaint::RectShape::filled(
                    accent_bar,
                    CornerRadius::same(1),
                    p.ink_on(p.accent, p.selection),
                )
                .into(),
            ]),
        );
    } else if hovered {
        ui.painter().set(
            bg_slot,
            egui::epaint::RectShape::filled(resp.rect, CornerRadius::same(4), p.hover),
        );
    } else if row_idx % 2 == 1 {
        ui.painter().set(
            bg_slot,
            egui::epaint::RectShape::filled(resp.rect, CornerRadius::same(3), zebra_bg),
        );
    }

    if resp.clicked() {
        *focus = Focus::Event(e.seq);
        return true;
    }
    false
}

fn paint_target_label(
    ui: &mut egui::Ui,
    view: &View,
    target: &str,
    base_bg: Color32,
    muted_col: Color32,
    p: theme::Palette,
) {
    let label = format!("→ {}", view.model.label(target));
    if target.eq_ignore_ascii_case("user") || target == "*" {
        ui.label(design::semibold(label, 11.5_f32).color(p.ink_on(p.accent, base_bg)));
    } else if matches!(target, "runtime" | "system" | "System") {
        ui.label(design::medium(label, 11.5_f32).color(muted_col));
    } else {
        let raw_target = actor_color(view, target, p);
        ui.label(design::medium(label, 11.5_f32).color(p.ink_on(raw_target, base_bg)));
    }
}

fn kind_tag(e: &Entry, p: theme::Palette) -> (&'static str, Color32) {
    match e.kind.as_str() {
        "model_changed" => return ("COMPASS", p.purple),
        "reply" | "request_reply" => return ("REPLY", p.accent),
        "message"
            if !e.actor.is_empty()
                && !e.actor.eq_ignore_ascii_case("user")
                && !e.actor.starts_with("operator:")
                && !e.target.is_empty()
                && !e.target.eq_ignore_ascii_case("user")
                && !matches!(e.target.as_str(), "*" | "runtime" | "system" | "System")
                && !e.target.starts_with("operator:")
                && e.target != e.actor =>
        {
            return ("PEER", p.blue);
        }
        "package_review" => {
            let head = e
                .summary
                .split('·')
                .next()
                .unwrap_or(&e.summary)
                .to_ascii_lowercase();
            let tone = if head.contains("concern")
                || head.contains("contradict")
                || head.contains("fail")
                || head.contains("reject")
                || head.contains("defect")
                || head.contains("insufficient")
            {
                CORAL
            } else if head.contains("inconclusive") {
                p.amber
            } else {
                theme::GREEN
            };
            return ("REVIEW", tone);
        }
        "invitation" => return ("INVITE", p.amber),
        "invitation_response" => {
            let head = e
                .summary
                .split('·')
                .next()
                .unwrap_or(&e.summary)
                .trim()
                .to_ascii_lowercase();
            let txt_head = e
                .full_text
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if head.contains("declin") || txt_head.contains("declin") {
                return ("DECLINED", CORAL);
            }
            if head.contains("join")
                || head.contains("accept")
                || txt_head.contains("join")
                || txt_head.contains("accept")
            {
                return ("JOINED", theme::GREEN);
            }
            return ("RSVP", p.amber);
        }
        "contribution_proposal" => return ("PROPOSE", p.amber),
        "agreement_proposed" => return ("AGREE", INDIGO),
        "agreement_response" => {
            let head = e
                .summary
                .split('·')
                .next()
                .unwrap_or(&e.summary)
                .to_ascii_lowercase();
            let tone = if head.contains("dissent") {
                CORAL
            } else if head.contains("endorse") {
                theme::GREEN
            } else if head.contains("withdraw") {
                p.muted
            } else {
                INDIGO
            };
            return ("AGREE", tone);
        }
        "decision_rejected" => return ("REJECTED", CORAL),
        _ if is_local_cancellation_entry(e) => return ("CANCELLED", muted_amber_tone(p)),
        "provider_failure" | "runner_failure" => return ("ERROR", CORAL),
        "recovered_invocation" => {
            let is_uncertain = e.summary.to_ascii_lowercase().contains("uncertain")
                || e.full_text.to_ascii_lowercase().contains("uncertain");
            return if is_uncertain {
                ("UNCERTAIN", CORAL)
            } else {
                ("RECOVERED", p.amber)
            };
        }
        "inference_recovery_scheduled" => return ("RETRY", p.amber),
        "appraisal_skipped" => return ("SKIPPED", p.amber),
        "control_changed" if is_error_pause_control(e) => {
            let is_canceled = e.summary.to_ascii_lowercase().contains("cancel")
                || e.full_text.to_ascii_lowercase().contains("cancel");
            return (if is_canceled { "CANCELED" } else { "PAUSED" }, CORAL);
        }
        "delegated_consultation" => return ("CONSULT", TEAL),
        k if k.starts_with("delegated_") => return ("WORKCELL", TEAL),
        "delivery_check" => {
            let tone = if e.summary.starts_with("Check failed") {
                CORAL
            } else {
                theme::GREEN
            };
            return ("CHECK", tone);
        }
        _ => {}
    }
    match e.kind_group {
        EntryKind::Dialogue => ("MSG", p.accent),
        EntryKind::Delivery => ("DELIVERY", TEAL),
        EntryKind::Tool => ("TOOL", PURPLE),
        EntryKind::Outcome => ("OUTCOME", theme::GREEN),
        EntryKind::Agreement => ("AGREE", INDIGO),
        EntryKind::System => ("SYS", p.muted),
    }
}

fn live_row_detail(person: &PersonaNow) -> String {
    let target_leaf = person
        .tool_target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| {
            let trimmed = t.trim_end_matches(['/', '\\']);
            trimmed
                .rsplit(['/', '\\'])
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(t)
        });
    if let Some(detail) = person
        .active_phase_detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(tgt) = target_leaf {
            if !detail.contains(tgt) {
                return format!("{detail} · {}", clip(tgt, 36));
            }
        }
        return clip(detail, 88);
    }
    if let Some(tool) = person
        .tool
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let verb = if person.tool_queued { "Queued" } else { "Running" };
        return match target_leaf {
            Some(tgt) => format!("{verb} {} · {}", clip(tool, 24), clip(tgt, 36)),
            None => format!("{verb} {}", clip(tool, 32)),
        };
    }
    if let Some(draft) = person
        .live_draft
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("Streaming · {}", clip(draft, 72));
    }
    if !person.doing.trim().is_empty() {
        clip(person.doing.trim(), 84)
    } else {
        person.state.label().to_owned()
    }
}

fn paint_pinned_live_rows(
    ui: &mut Ui,
    view: &View,
    live_personas: &[&PersonaNow],
    now_unix: i64,
    focus: &mut Focus,
    p: theme::Palette,
    dark: bool,
) {
    let time = ui.input(|i| i.time);
    let breath = 0.45_f32 + 0.55_f32 * (((time * 3.4_f64).sin() as f32) * 0.5_f32 + 0.5_f32);
    let max_shown = live_personas.len().min(4);
    let mut clicked_persona: Option<String> = None;

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0_f32;
        ui.style_mut().interaction.selectable_labels = false;
        for &person in live_personas.iter().take(max_shown) {
            let selected = *focus == Focus::Persona(person.id.clone());
            let base_bg = if selected {
                p.selection
            } else {
                p.panel
                    .lerp_to_gamma(TEAL, if dark { 0.085_f32 } else { 0.055_f32 })
            };
            let teal_ink = p.ink_on(TEAL, base_bg);
            let person_col = p.ink_on(view.color(&person.id), base_bg);
            let elapsed = stream::format_elapsed_at(person.call_started_at, now_unix);
            let detail = live_row_detail(person);
            let bytes_txt =
                (person.stream_bytes > 0).then(|| stream::format_bytes(person.stream_bytes));
            let row_w = ui.available_width().max(120.0_f32);

            let bg_slot = ui.painter().add(Shape::Noop);
            let row_resp = ui
                .allocate_ui_with_layout(
                    vec2(row_w, ROW_HEIGHT),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(row_w);
                        ui.set_min_height(ROW_HEIGHT);
                        ui.set_max_height(ROW_HEIGHT);
                        egui::Sides::new()
                            .height(ROW_HEIGHT)
                            .spacing(6.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.add_space(6.0_f32);
                                    let (dot_r, _) = ui.allocate_exact_size(
                                        vec2(8.0_f32, 8.0_f32),
                                        Sense::hover(),
                                    );
                                    ui.painter().circle_filled(
                                        dot_r.center(),
                                        4.0_f32,
                                        teal_ink.gamma_multiply(0.26_f32 * breath),
                                    );
                                    ui.painter()
                                        .circle_filled(dot_r.center(), 2.3_f32, teal_ink);

                                    mini_pill(ui, "LIVE", TEAL, p, dark);

                                    if let Some(ref el) = elapsed {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(el)
                                                    .monospace()
                                                    .size(10.0_f32)
                                                    .color(teal_ink),
                                            )
                                            .extend()
                                            .selectable(false),
                                        );
                                    }

                                    paint_dot(ui, person_col, 5.5_f32);
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(&person.label, 12.0_f32)
                                                .color(person_col),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                    if let Some(wc) = person.active_workcell.as_ref() {
                                        let wc_tone = if wc.did_failover() { p.amber } else { TEAL };
                                        mini_pill(ui, &wc.badge_label(), wc_tone, p, dark);
                                    }

                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&detail).size(11.5_f32).color(p.text),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                },
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    ui.add_space(5.0_f32);
                                    if let Some(ref b_txt) = bytes_txt {
                                        mini_pill(ui, b_txt, TEAL, p, dark);
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(person.state.label())
                                                .monospace()
                                                .size(9.5_f32)
                                                .color(p.muted),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                },
                            );
                    },
                )
                .response;

            let click_id = ui.id().with(("timeline-live-row", &person.id));
            let resp = ui
                .interact(row_resp.rect, click_id, Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    let mut tip = format!("{} · {} (live now)", person.label, person.state.label());
                    if let Some(ref el) = elapsed {
                        tip.push_str(&format!(" · {el}"));
                    }
                    if !detail.is_empty() {
                        tip.push_str(&format!("\n{detail}"));
                    }
                    if let Some(tgt) = person
                        .tool_target
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        tip.push_str(&format!("\nTarget: {tgt}"));
                    }
                    if let Some(wc) = person.active_workcell.as_ref() {
                        tip.push_str(&format!("\nWorkcell: {}", wc.badge_label()));
                        if let Some(mid) = wc
                            .model_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            tip.push_str(&format!(" ({mid})"));
                        }
                    }
                    if let Some(ref b_txt) = bytes_txt {
                        tip.push_str(&format!("\nStreamed: {b_txt}"));
                    }
                    ui.label(tip);
                });
            let fill = if selected {
                p.selection
            } else if resp.hovered() {
                p.hover
            } else {
                base_bg
            };
            let accent_bar = Rect::from_min_max(
                pos2(row_resp.rect.left(), row_resp.rect.top() + 2.0_f32),
                pos2(row_resp.rect.left() + 2.5_f32, row_resp.rect.bottom() - 2.0_f32),
            );
            ui.painter().set(
                bg_slot,
                Shape::Vec(vec![
                    egui::epaint::RectShape::filled(row_resp.rect, CornerRadius::same(4), fill)
                        .into(),
                    egui::epaint::RectShape::stroke(
                        row_resp.rect,
                        CornerRadius::same(4),
                        Stroke::new(0.75_f32, teal_ink.gamma_multiply(0.32_f32)),
                        StrokeKind::Inside,
                    )
                    .into(),
                    egui::epaint::RectShape::filled(
                        accent_bar,
                        CornerRadius::same(1),
                        teal_ink.gamma_multiply(breath),
                    )
                    .into(),
                ]),
            );
            if resp.clicked() {
                clicked_persona = Some(person.id.clone());
            }
        }

        if live_personas.len() > max_shown {
            let extra = live_personas.len().saturating_sub(max_shown);
            ui.label(
                RichText::new(format!("+{extra} more live"))
                    .monospace()
                    .size(9.5_f32)
                    .color(p.ink_on(TEAL, p.panel)),
            );
        }

        let (sep_r, _) =
            ui.allocate_exact_size(vec2(ui.available_width().max(16.0_f32), 2.0_f32), Sense::hover());
        ui.painter().line_segment(
            [
                pos2(sep_r.left(), sep_r.center().y),
                pos2(sep_r.right(), sep_r.center().y),
            ],
            Stroke::new(0.75_f32, p.hairline),
        );
    });

    if let Some(pid) = clicked_persona {
        *focus = Focus::Persona(pid);
    }
}

fn mini_pill(ui: &mut egui::Ui, label: &str, tone: Color32, p: theme::Palette, dark: bool) {
    let fill = p
        .panel
        .lerp_to_gamma(tone, if dark { 0.16_f32 } else { 0.11_f32 });
    let ink = p.ink_on(tone, fill);
    let galley = WidgetText::from(design::mono_bold(label, 9.5_f32).color(ink)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let gsz = galley.size();
    let pad_x = 5.0_f32;
    let w = (gsz.x + pad_x * 2.0_f32).ceil();
    let h = (gsz.y + 3.0_f32).clamp(15.0_f32, ROW_HEIGHT - 4.0_f32);
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(0.65_f32, ink.gamma_multiply(0.35_f32)),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(rect.center().x - gsz.x * 0.5_f32, rect.center().y - gsz.y * 0.5_f32),
        galley,
        ink,
    );
}

fn paint_event_tag(
    ui: &mut egui::Ui,
    label: &str,
    tone: Color32,
    min_slot_w: f32,
    base_bg: Color32,
    p: theme::Palette,
) {
    let ink = p.ink_on(tone, base_bg);
    let galley = WidgetText::from(design::mono_bold(label, 9.8_f32).color(ink)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let gsz = galley.size();
    let slot_w = gsz.x.ceil().max(min_slot_w);
    let (rect, _) = ui.allocate_exact_size(vec2(slot_w, ROW_HEIGHT), Sense::hover());
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    let cy = rect.center().y;
    painter.galley(pos2(rect.left(), cy - gsz.y * 0.5_f32), galley, ink);
}

fn paint_dot(ui: &mut egui::Ui, color: Color32, diameter: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(diameter, diameter), egui::Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), diameter * 0.5_f32, color);
}

fn actor_color(view: &View, actor: &str, p: theme::Palette) -> Color32 {
    if actor.is_empty() || matches!(actor, "User" | "user" | "*") {
        p.accent
    } else if matches!(actor, "runtime" | "system" | "System") {
        p.muted
    } else {
        view.color(actor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::neural::data::Snapshot;
    use crate::desktop::neural::stage::model::Builder;
    use ai_personas::neural::live::RunnerObservation;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn full_header_stats(model: &StageModel, scope_work: Option<&str>, state: &State) -> (usize, usize) {
        let focus_node = if state.follow_focus {
            state.pinned_focus.as_ref()
        } else {
            None
        };
        let (collapsed, _, _, _) = collect_scoped_collapsed_rows(
            model,
            scope_work,
            state.quiet,
            state.follow_focus,
            focus_node,
        );
        let errors = collapsed
            .iter()
            .filter(|r| {
                model
                    .timeline
                    .get(r.timeline_idx)
                    .is_some_and(|e| is_error_entry(e))
            })
            .count();
        (collapsed.len(), errors)
    }

    #[test]
    fn raw_log_header_stats_incremental_matches_full_scan() {
        let mut builder = Builder::default();
        let mut state = State::default();
        let streams = BTreeMap::new();

        let snap1 = Snapshot {
            events: vec![
                json!({
                    "event": 10,
                    "created": 1_700_000_010,
                    "kind": "message",
                    "work": "w1",
                    "actor": "ada",
                    "target": "solis",
                    "body": { "text": "hello" }
                }),
                json!({
                    "event": 11,
                    "created": 1_700_000_011,
                    "kind": "provider_failure",
                    "work": "w1",
                    "actor": "ada",
                    "target": "ada",
                    "body": { "error": "timeout" }
                }),
            ],
            ..Default::default()
        };
        let m1 = builder.build(Some(&snap1), &RunnerObservation::Unobserved, &streams);
        assert_eq!(
            raw_log_header_stats_for_model(&m1, Some("w1"), &mut state),
            full_header_stats(&m1, Some("w1"), &state)
        );
        assert_eq!(raw_log_header_stats_for_model(&m1, Some("w1"), &mut state), (2, 1));

        // Append normal in-scope event + out-of-scope event (hits incremental fast-path).
        let snap2 = Snapshot {
            events: vec![
                json!({
                    "event": 12,
                    "created": 1_700_000_012,
                    "kind": "message",
                    "work": "w1",
                    "actor": "solis",
                    "target": "ada",
                    "body": { "text": "reply" }
                }),
                json!({
                    "event": 13,
                    "created": 1_700_000_013,
                    "kind": "message",
                    "work": "w2",
                    "actor": "solis",
                    "target": "ada",
                    "body": { "text": "other work" }
                }),
            ],
            ..Default::default()
        };
        let m2 = builder.build(Some(&snap2), &RunnerObservation::Unobserved, &streams);
        assert_eq!(
            raw_log_header_stats_for_model(&m2, Some("w1"), &mut state),
            full_header_stats(&m2, Some("w1"), &state)
        );
        assert_eq!(raw_log_header_stats_for_model(&m2, Some("w1"), &mut state), (3, 1));

        // Append collapsible runner_failure + runtime control_changed pair (falls back cleanly).
        let snap3 = Snapshot {
            events: vec![
                json!({
                    "event": 14,
                    "created": 1_700_000_020,
                    "kind": "runner_failure",
                    "work": "w1",
                    "actor": "runtime",
                    "target": "ada",
                    "body": { "error": "quota" }
                }),
                json!({
                    "event": 15,
                    "created": 1_700_000_021,
                    "kind": "control_changed",
                    "work": "w1",
                    "actor": "runtime",
                    "target": "ada",
                    "body": { "reason": "paused after failure" }
                }),
            ],
            ..Default::default()
        };
        let m3 = builder.build(Some(&snap3), &RunnerObservation::Unobserved, &streams);
        assert_eq!(
            raw_log_header_stats_for_model(&m3, Some("w1"), &mut state),
            full_header_stats(&m3, Some("w1"), &state)
        );
        assert_eq!(raw_log_header_stats_for_model(&m3, Some("w1"), &mut state), (4, 2));

        // Prepend older historical backfill event (falls back cleanly because first_event_seq changes).
        let snap4 = Snapshot {
            is_backfill_only: true,
            older_events: vec![json!({
                "event": 5,
                "created": 1_700_000_005,
                "kind": "message",
                "work": "w1",
                "actor": "ada",
                "target": "solis",
                "body": { "text": "older history" }
            })],
            ..Default::default()
        };
        let m4 = builder.build(Some(&snap4), &RunnerObservation::Unobserved, &streams);
        assert_eq!(
            raw_log_header_stats_for_model(&m4, Some("w1"), &mut state),
            full_header_stats(&m4, Some("w1"), &state)
        );
        assert_eq!(raw_log_header_stats_for_model(&m4, Some("w1"), &mut state), (5, 2));
    }

    #[test]
    fn header_stats_cache_rolling_window_accurate_past_2000_cap() {
        let mut builder = Builder::default();
        let streams = BTreeMap::new();
        let mut initial_events = Vec::with_capacity(2_000);
        for seq in 1..=2_000_i64 {
            let work = if seq.unsigned_abs().is_multiple_of(3) {
                "w2"
            } else {
                "w1"
            };
            let (kind, body) = if seq <= 3 || seq == 1_999 {
                ("decision_rejected", json!({ "reason": "bad move" }))
            } else if seq == 6 {
                ("runner_failure", json!({ "error": "quota" }))
            } else {
                ("message", json!({ "text": format!("msg {seq}") }))
            };
            initial_events.push(json!({
                "event": seq,
                "created": 1_700_000_000 + seq,
                "kind": kind,
                "work": work,
                "actor": "ada",
                "target": "solis",
                "body": body
            }));
        }
        let snap0 = Snapshot {
            events: initial_events,
            ..Default::default()
        };
        let m0 = builder.build(Some(&snap0), &RunnerObservation::Unobserved, &streams);
        assert_eq!(m0.timeline.len(), 2_000);

        let mut state = State::default();
        let stats0 = raw_log_header_stats_for_model(&m0, None, &mut state);
        assert_eq!(stats0, full_header_stats(&m0, None, &state));
        assert_eq!(stats0, (2_000, 5));
        assert_eq!(state.rolling_fast_path_hits, 0);

        // Roll forward by 5 non-collapsible events: evicts seqs 1..=5 (3 errors + 2 normal)
        // and appends seqs 2001..=2005 (2 errors + 3 normal). Must hit O(Δ) rolling fast path!
        let snap1 = Snapshot {
            events: (2_001..=2_005_i64)
                .map(|seq| {
                    let (kind, body) = if seq <= 2_002 {
                        ("decision_rejected", json!({ "reason": "tail err" }))
                    } else {
                        ("message", json!({ "text": format!("tail {seq}") }))
                    };
                    json!({
                        "event": seq,
                        "created": 1_700_000_000 + seq,
                        "kind": kind,
                        "work": "w1",
                        "actor": "ada",
                        "target": "solis",
                        "body": body
                    })
                })
                .collect(),
            ..Default::default()
        };
        let m1 = builder.build(Some(&snap1), &RunnerObservation::Unobserved, &streams);
        assert_eq!(m1.timeline.len(), 2_000);
        assert_eq!(m1.timeline.first().map(|e| e.seq), Some(6));
        assert_eq!(m1.timeline.last().map(|e| e.seq), Some(2_005));

        let stats1 = raw_log_header_stats_for_model(&m1, None, &mut state);
        assert_eq!(stats1, full_header_stats(&m1, None, &state));
        assert_eq!(stats1, (2_000, 4));
        assert_eq!(state.rolling_fast_path_hits, 1);

        // Roll forward by 1 event, evicting collapsible seq 6 (`runner_failure`):
        // must safely fall back to full scan and stay exact.
        let snap2 = Snapshot {
            events: vec![json!({
                "event": 2_006,
                "created": 1_700_002_006,
                "kind": "message",
                "work": "w1",
                "actor": "ada",
                "target": "solis",
                "body": { "text": "evict collapsible" }
            })],
            ..Default::default()
        };
        let m2 = builder.build(Some(&snap2), &RunnerObservation::Unobserved, &streams);
        let stats2 = raw_log_header_stats_for_model(&m2, None, &mut state);
        assert_eq!(stats2, full_header_stats(&m2, None, &state));
        assert_eq!(stats2, (2_000, 3));
        assert_eq!(state.rolling_fast_path_hits, 1);

        // Work-scoped rolling update past 2,000 cap also hits O(Δ) fast path accurately.
        let mut scoped_state = State::default();
        assert_eq!(
            raw_log_header_stats_for_model(&m2, Some("w1"), &mut scoped_state),
            full_header_stats(&m2, Some("w1"), &scoped_state)
        );
        let snap3 = Snapshot {
            events: vec![json!({
                "event": 2_007,
                "created": 1_700_002_007,
                "kind": "decision_rejected",
                "work": "w1",
                "actor": "ada",
                "target": "solis",
                "body": { "reason": "scoped err" }
            })],
            ..Default::default()
        };
        let m3 = builder.build(Some(&snap3), &RunnerObservation::Unobserved, &streams);
        let scoped_stats = raw_log_header_stats_for_model(&m3, Some("w1"), &mut scoped_state);
        assert_eq!(scoped_stats, full_header_stats(&m3, Some("w1"), &scoped_state));
        assert_eq!(scoped_state.rolling_fast_path_hits, 1);
    }
}
