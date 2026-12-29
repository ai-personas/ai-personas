//! Activity-scoped observations, retained events, and human participation.
pub(super) mod draft;
mod feed;
use feed::Hold;
mod tool_result;
mod journal;
mod work_status;
pub(super) use work_status::{peer_wakes, wake_event_name, wake_labels};

use super::*;
use crate::desktop::fmt as desktop_fmt;
use ai_personas::neural::live::RunnerObservation;
use std::collections::VecDeque;

const PAGE: usize = 30;
const WIDE: f32 = 728.0_f32;

#[derive(Clone, Copy, Default, PartialEq)]
enum View {
    #[default]
    Live,
    Work,
    Journal,
    Status,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Pane {
    #[default]
    Timeline,
    People,
    Message,
}

enum WorkSection {
    Deliveries,
    BriefFiles,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    Highlights,
    All,
    Broadcasts,
    Messages,
    WithYou,
    Files,
    Tools,
    Problems,
}

impl Filter {
    const OPTIONS: [(Self, &'static str); 8] = [
        (Self::Highlights, "Highlights"),
        (Self::All, "All events"),
        (Self::Broadcasts, "Broadcasts"),
        (Self::Messages, "Messages"),
        (Self::WithYou, "With you"),
        (Self::Files, "Files"),
        (Self::Tools, "Tools"),
        (Self::Problems, "Problems"),
    ];

    fn label(self) -> &'static str {
        Self::OPTIONS
            .iter()
            .find(|(f, _)| *f == self)
            .map_or("Highlights", |(_, name)| *name)
    }

    fn includes(self, event: &Value) -> bool {
        let kind = s(event, "kind");
        let tool = s(&event["body"], "tool");
        let is_tool = kind == "tool_result";
        let file = event["tool_outcome"]["file_reference"].is_string();
        let problem = is_problem_event(event);
        match self {
            Self::Highlights if is_tool => {
                file || problem
                    || matches!(
                        tool,
                        "asset.save"
                            | "asset.import"
                            | "asset.organize"
                            | "asset.register"
                            | "host.command"
                            | "host.start"
                            | "host.cancel"
                            | "command.run"
                            | "command.local"
                            | "workspace.open"
                            | "workspace.bundle"
                            | "workspace.write"
                            | "workspace.edit"
                            | "web.fetch"
                            | "web.search"
                            | "web.browse"
                            | "compute.run"
                            | "document.render_pdf"
                            | "geometry.render"
                    )
            }
            Self::Highlights => kind != "appraisal_selected",
            Self::All => true,
            Self::Broadcasts => is_broadcast_message(event),
            Self::Messages => matches!(
                kind,
                "message"
                    | "reply"
                    | "user_message"
                    | "initialization_note"
                    | "human_request"
                    | "human_request_packet"
                    | "human_request_progress"
                    | "human_request_withdrawn"
                    | "asset_feedback"
                    | "request_message_sent"
                    | "request_review_sent"
                    | "requester_message"
                    | "requester_review"
                    | "request_reply"
                    | "delegated_consultation"
                    | "delegated_task_completed"
            ),
            Self::WithYou => {
                recipient(event) == "user"
                    || matches!(
                        kind,
                        "user_message"
                            | "human_request_progress"
                            | "user_acceptance"
                            | "requirements_amended"
                            | "explicit_resume"
                    )
                    || event["body"]["author_kind"] == "operator"
                    || event["body"]["recipient_kind"] == "operator"
            }
            Self::Files => {
                file || event["tool_outcome"]["retrieved_object"].is_string() || event["tool_outcome"]["captured_zip"].is_string()
                    || captured_files(event).is_some()
                    || human_file_count(event) > 0 || feedback_reference(event).is_some()
                    || matches!(
                        kind,
                         "delivery" | "request_delivery" | "human_request_packet" | "package_review" | "user_acceptance" | "asset_feedback"
                    )
                    || (is_tool && matches!(
                        tool,
                        "asset.save"
                            | "asset.register"
                            | "asset.retire"
                            | "workspace.write"
                            | "workspace.edit"
                            | "geometry.render"
                            | "document.render_pdf"
                    ))
            }
            Self::Tools => is_tool,
            Self::Problems => problem,
        }
    }
}

fn event_seq(event: &Value) -> Option<i64> {
    event["event"].as_i64().or_else(|| event["seq"].as_i64())
}

#[derive(Default)]
struct SwimlaneCache {
    work: String,
    cursor: i64,
    events_len: usize,
    first_seq: Option<i64>,
    dialogue_n: u64,
    tool_n: u64,
    challenge_n: u64,
    agreement_n: u64,
    recent_indices: Vec<usize>,
}

impl SwimlaneCache {
    fn sync(&mut self, work: &str, cursor: i64, events: &[Value]) {
        let first_seq = events.first().and_then(event_seq);
        if self.work == work
            && self.cursor == cursor
            && self.events_len == events.len()
            && self.first_seq == first_seq
        {
            return;
        }
        if self.work == work
            && self.events_len > 0
            && events.len() > self.events_len
            && cursor >= self.cursor
            && self.first_seq == first_seq
        {
            for (idx, ev) in events.iter().enumerate().skip(self.events_len) {
                if ev["work"] != work {
                    continue;
                }
                match TurnVoice::classify(ev) {
                    TurnVoice::Dialogue => self.dialogue_n += 1,
                    TurnVoice::ToolAction => self.tool_n += 1,
                    TurnVoice::Challenge => self.challenge_n += 1,
                    TurnVoice::Agreement => self.agreement_n += 1,
                    TurnVoice::System => {}
                }
                self.recent_indices.push(idx);
            }
            if self.recent_indices.len() > 48 {
                let excess = self.recent_indices.len() - 48;
                self.recent_indices.drain(..excess);
            }
            self.cursor = cursor;
            self.events_len = events.len();
            return;
        }
        self.work.clear();
        self.work.push_str(work);
        self.cursor = cursor;
        self.events_len = events.len();
        self.first_seq = first_seq;
        self.dialogue_n = 0;
        self.tool_n = 0;
        self.challenge_n = 0;
        self.agreement_n = 0;
        self.recent_indices.clear();
        for (idx, ev) in events.iter().enumerate().rev() {
            if ev["work"] != work {
                continue;
            }
            match TurnVoice::classify(ev) {
                TurnVoice::Dialogue => self.dialogue_n += 1,
                TurnVoice::ToolAction => self.tool_n += 1,
                TurnVoice::Challenge => self.challenge_n += 1,
                TurnVoice::Agreement => self.agreement_n += 1,
                TurnVoice::System => {}
            }
            if self.recent_indices.len() < 48 {
                self.recent_indices.push(idx);
            }
        }
        self.recent_indices.reverse();
    }
}

#[derive(Default)]
struct StanceWhisperCache {
    work: String,
    snapshot_generation: u64,
    decisions_generation: u64,
    last_decision_inv: String,
    /// Pre-formatted whisper (`"↑ a  ·  ↑ b"`), tooltip (`"↑ a · ↑ b"`), and contextual flag keyed by invocation ID.
    by_invocation: std::collections::HashMap<String, (String, String, bool)>,
    /// Pre-formatted fallback whisper, tooltip, and contextual flag keyed by persona actor ID for `self.work`.
    by_actor: std::collections::HashMap<String, (String, String, bool)>,
    /// Index into `App::character_decisions` of the latest decision per actor in `self.work`.
    latest_decision_by_actor: std::collections::HashMap<String, usize>,
}

impl StanceWhisperCache {
    fn format_entry(drives: &[String], contextual: bool) -> Option<(String, String, bool)> {
        if drives.is_empty() {
            return None;
        }
        let card = drives
            .iter()
            .map(|d| format!("↑ {d}"))
            .collect::<Vec<_>>()
            .join("  ·  ");
        let tip = format!("↑ {}", drives.join(" · ↑ "));
        Some((card, tip, contextual))
    }

    fn sync(
        &mut self,
        work: &str,
        generations: (u64, u64),
        decisions: &[Value],
        participations: &[Value],
        evaluations: &BTreeMap<String, ai_personas::persona_model::Evaluation>,
        characters: &BTreeMap<String, Arc<data::Character>>,
    ) {
        let (snapshot_generation, decisions_generation) = generations;
        let last_inv = decisions
            .last()
            .and_then(|d| d["invocation"].as_str())
            .unwrap_or("");
        if self.work == work
            && self.snapshot_generation == snapshot_generation
            && self.decisions_generation == decisions_generation
            && self.last_decision_inv == last_inv
        {
            return;
        }
        self.work.clear();
        self.work.push_str(work);
        self.snapshot_generation = snapshot_generation;
        self.decisions_generation = decisions_generation;
        self.last_decision_inv.clear();
        self.last_decision_inv.push_str(last_inv);
        self.by_invocation.clear();
        self.by_actor.clear();
        self.latest_decision_by_actor.clear();

        // Single reverse pass: latest decision per actor in `work` + dominant poles per invocation.
        for (idx, d) in decisions.iter().enumerate().rev() {
            if d["work"].as_str() == Some(work) {
                if let Some(actor) = d["actor"].as_str().filter(|a| !a.is_empty()) {
                    self.latest_decision_by_actor
                        .entry(actor.to_owned())
                        .or_insert(idx);
                }
            }
            let Some(inv) = d["invocation"].as_str().filter(|i| !i.is_empty()) else {
                continue;
            };
            if self.by_invocation.contains_key(inv) {
                continue;
            }
            let contextual = d["basis"].as_str() == Some("contextual");
            let drives: Vec<String> = d
                .get("character_state")
                .and_then(|st| st.get("dominant_poles"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    item.get("axis")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                })
                .map(journal::clean_axis_label)
                .filter(|s| !s.is_empty())
                .take(3)
                .collect();
            if let Some(entry) = Self::format_entry(&drives, contextual) {
                self.by_invocation.insert(inv.to_owned(), entry);
            }
        }

        // Pre-index fallback drives per actor: work participation's last_evaluation first, then baseline.
        for r in participations {
            let b = &r["body"];
            if b["work"].as_str() != Some(work) {
                continue;
            }
            let Some(actor) = b["persona"].as_str().filter(|a| !a.is_empty()) else {
                continue;
            };
            if self.by_actor.contains_key(actor) {
                continue;
            }
            if let Some(ev) = b["last_evaluation"]
                .as_str()
                .and_then(|eref| evaluations.get(eref))
            {
                let drives: Vec<String> = widgets::top_drives(ev, 3)
                    .into_iter()
                    .map(|(axis, _)| journal::clean_axis_label(&axis))
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(entry) = Self::format_entry(&drives, true) {
                    self.by_actor.insert(actor.to_owned(), entry);
                }
            }
        }
        for (actor, ch) in characters {
            if self.by_actor.contains_key(actor) {
                continue;
            }
            let drives: Vec<String> = widgets::top_drives(&ch.baseline, 3)
                .into_iter()
                .map(|(axis, _)| journal::clean_axis_label(&axis))
                .filter(|s| !s.is_empty())
                .collect();
            if let Some(entry) = Self::format_entry(&drives, false) {
                self.by_actor.insert(actor.clone(), entry);
            }
        }
    }

    fn lookup(&self, invocation: &str, actor: &str) -> Option<(&str, &str, bool)> {
        if !invocation.is_empty() {
            if let Some((card, tip, ctx)) = self.by_invocation.get(invocation) {
                return Some((card.as_str(), tip.as_str(), *ctx));
            }
        }
        if !actor.is_empty() {
            if let Some((card, tip, ctx)) = self.by_actor.get(actor) {
                return Some((card.as_str(), tip.as_str(), *ctx));
            }
        }
        None
    }
}

pub(super) struct Board {
    view: View,
    scope: String,
    pane: Pane,
    message_requested: bool,
    filter: Filter,
    person: String,
    search: String,
    person_labels: BTreeMap<String, String>,
    labels_generation: u64,
    first_seq: Option<i64>,
    indexed: usize,
    matches: Vec<usize>,
    broadcast_count: usize,
    message_count: usize,
    file_count: usize,
    problem_count: usize,
    swimlane: SwimlaneCache,
    stance_whispers: StanceWhisperCache,
    hold: Option<Hold>,
    limit: usize,
    jump_to_latest: bool,
    work_focus: Option<WorkSection>,
    journal: journal::Journal,
    expanded: Option<i64>,
    draft_call: String,
    traces: BTreeMap<String, VecDeque<(i64, u64)>>,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            view: View::Live,
            scope: String::new(),
            pane: Pane::Timeline,
            message_requested: false,
            filter: Filter::Highlights,
            person: String::new(),
            search: String::new(),
            person_labels: BTreeMap::new(),
            labels_generation: 0,
            first_seq: None,
            indexed: 0,
            matches: Vec::new(),
            broadcast_count: 0,
            message_count: 0,
            file_count: 0,
            problem_count: 0,
            swimlane: SwimlaneCache::default(),
            stance_whispers: StanceWhisperCache::default(),
            hold: None,
            limit: PAGE,
            jump_to_latest: true,
            work_focus: None,
            journal: Default::default(),
            expanded: None,
            draft_call: String::new(),
            traces: BTreeMap::new(),
        }
    }
}

impl Board {
    pub(super) fn show_activity(&mut self, work: &str) {
        self.select_scope(work);
        self.view = View::Live;
    }

    pub(super) fn show_message(&mut self, work: &str) {
        self.select_scope(work);
        self.message_requested = true;
    }

    pub(super) fn show_person_timeline(&mut self, work: &str, person: &str) {
        self.show_activity(work);
        self.message_requested = false;
        self.pane = Pane::Timeline;
        self.filter = Filter::All;
        self.person = person.to_owned();
        self.search.clear();
        self.hold = None;
        self.reset_filter();
    }

    pub(super) fn show_event(&mut self, work: &str, sequence: i64, observed: i64) {
        self.show_activity(work);
        self.message_requested = false;
        self.pane = Pane::Timeline;
        self.filter = Filter::All;
        self.person.clear();
        self.search.clear();
        self.reset_filter();
        self.hold = Some(Hold::new(sequence, observed));
        self.expanded = Some(sequence);
    }

    pub(super) fn take_delivery_focus(&mut self) -> bool {
        self.work_focus
            .take_if(|focus| matches!(focus, WorkSection::Deliveries))
            .is_some()
    }

    pub(super) fn take_files_focus(&mut self) -> bool {
        self.work_focus
            .take_if(|focus| matches!(focus, WorkSection::BriefFiles))
            .is_some()
    }

    fn select_scope(&mut self, work: &str) {
        if self.scope != work {
            *self = Self {
                view: self.view,
                scope: work.into(),
                ..Self::default()
            };
        }
    }

    fn reset_index(&mut self) {
        self.indexed = 0;
        self.matches.clear();
        self.broadcast_count = 0;
        self.message_count = 0;
        self.file_count = 0;
        self.problem_count = 0;
    }

    fn reset_filter(&mut self) {
        self.reset_index();
        self.expanded = None;
        self.limit = PAGE;
        self.jump_to_latest = true;
    }

    fn index(&mut self, events: &[Value]) {
        let first_seq = events.first().and_then(event_seq);
        if self.first_seq != first_seq || self.indexed > events.len() {
            if self.indexed > events.len() {
                self.reset_filter();
            } else if self.indexed > 0 {
                self.reset_index();
            }
            self.first_seq = first_seq;
        }
        if self.indexed == events.len() {
            return;
        }
        let needle = self.search.trim().to_lowercase();
        for (offset, event) in events[self.indexed..].iter().enumerate() {
            if event["work"] != self.scope
                || !(self.person.is_empty()
                    || event["actor"] == self.person
                    || recipient(event) == self.person)
                || (!needle.is_empty() && !event_matches_search(event, &needle, &self.person_labels))
            {
                continue;
            }
            let broadcast = Filter::Broadcasts.includes(event);
            let message = Filter::Messages.includes(event);
            let file = Filter::Files.includes(event);
            let problem = Filter::Problems.includes(event);
            if broadcast {
                self.broadcast_count += 1;
            }
            if message {
                self.message_count += 1;
            }
            if file {
                self.file_count += 1;
            }
            if problem {
                self.problem_count += 1;
            }
            let included = match self.filter {
                Filter::Broadcasts => broadcast,
                Filter::Messages => message,
                Filter::Files => file,
                Filter::Problems => problem,
                other => other.includes(event),
            };
            if !included {
                continue;
            }
            let index = self.indexed + offset;
            // Current deliveries have a public notice and an addressed package
            // in one transaction. Older activities may contain just the notice.
            if self.filter == Filter::Highlights
                && event["kind"] == "delivery"
                && event["target"] == "*"
                && event["body"]["reference"].is_string()
                && events.get(index + 1).is_some_and(|next| {
                    next["kind"] == "delivery"
                        && next["work"] == self.scope
                        && next["target"] != "*"
                        && next["body"]["reference"] == event["body"]["reference"]
                })
            {
                continue;
            }
            self.matches.push(index);
        }
        self.indexed = events.len();
    }

    fn observe(&mut self, calls: &[Value], runner: &RunnerObservation) {
        let observed = |call: &Value| {
            call["work"] == self.scope && runner.has_worker(s(call, "work"), s(call, "actor"))
        };
        self.traces.retain(|id, _| {
            calls.iter().any(|c| c["id"] == *id && observed(c))
        });
        for call in calls.iter().filter(|c| observed(c)) {
            let (Some(at), Some(bytes)) =
                (call["observed_at"].as_i64(), call["stream_bytes"].as_u64())
            else {
                continue;
            };
            let samples = self.traces.entry(s(call, "id").into()).or_default();
            match samples.back_mut() {
                Some((time, count)) if *time == at => *count = (*count).max(bytes),
                Some((time, count)) if at < *time || bytes <= *count => {}
                _ => {
                    samples.push_back((at, bytes));
                    if samples.len() > 32 {
                        samples.pop_front();
                    }
                }
            }
        }
    }
}

fn is_problem_event(event: &Value) -> bool {
    event["tool_outcome"]["problem"] == true
        || matches!(
            s(event, "kind"),
            "provider_failure"
                | "decision_rejected"
                | "character_input_unverified"
                | "uncertain_effect"
                | "uncertain_job"
                | "runner_failure"
                | "recovered_invocation"
        )
}

fn is_broadcast_message(event: &Value) -> bool {
    recipient(event) == "*"
        && matches!(
            s(event, "kind"),
            "message"
                | "reply"
                | "user_message"
                | "requester_message"
                | "request_message_sent"
                | "request_reply"
        )
}

const PEER_CONCERN_COLOR: Color32 = Color32::from_rgb(237, 133, 130);

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnVoice {
    Dialogue,
    ToolAction,
    Challenge,
    Agreement,
    System,
}

impl TurnVoice {
    fn classify(event: &Value) -> Self {
        match s(event, "kind") {
            "message"
            | "reply"
            | "user_message"
            | "requester_message"
            | "request_message_sent"
            | "request_reply" => Self::Dialogue,
            "tool_result" => Self::ToolAction,
            "package_review" | "dissent" | "decision_rejected" => Self::Challenge,
            "agreement_proposed" | "agreement_response" => Self::Agreement,
            _ => Self::System,
        }
    }
}

fn timeline_accent(event: &Value, p: theme::Palette) -> Option<Color32> {
    if is_problem_event(event) {
        return Some(p.ink(PEER_CONCERN_COLOR));
    }
    if is_broadcast_message(event) {
        return Some(p.ink(TEAL));
    }
    match s(event, "kind") {
        "delivery" | "request_delivery" => Some(p.ink(PURPLE)),
        "package_review" => Some(match s(&event["body"], "verdict") {
            "concern" => p.ink(PEER_CONCERN_COLOR),
            "supported" => p.ink(TEAL),
            _ => p.ink(theme::ACCENT),
        }),
        "user_acceptance" => Some(if event["body"]["decision"]["accepted"] == true {
            p.ink(theme::GREEN)
        } else {
            p.ink(theme::ACCENT)
        }),
        k if k.starts_with("delegated_") => Some(p.ink(TEAL)),
        _ => None,
    }
}

fn event_matches_search(
    event: &Value,
    needle: &str,
    labels: &BTreeMap<String, String>,
) -> bool {
    let ascii_needle = needle.is_ascii();
    let contains = |hay: &str| {
        !hay.is_empty()
            && if ascii_needle {
                desktop_fmt::contains_ascii_ci(hay, needle)
            } else {
                hay.to_lowercase().contains(needle)
            }
    };
    let actor = s(event, "actor");
    let target = recipient(event);
    if is_broadcast_message(event)
        && ("broadcast".contains(needle) || "all peers".contains(needle))
    {
        return true;
    }
    if contains(actor)
        || contains(target)
        || labels.get(actor).is_some_and(|l| l.contains(needle))
        || labels.get(target).is_some_and(|l| l.contains(needle))
        || contains(s(event, "kind"))
        || contains(event_text(event))
    {
        return true;
    }
    let body = &event["body"];
    let outcome = &event["tool_outcome"];
    if contains(s(body, "tool"))
        || contains(s(body, "title"))
        || contains(s(body, "delivery_title"))
        || contains(s(outcome, "argv0"))
        || contains(s(outcome, "label"))
        || contains(s(outcome, "file_path"))
        || contains(s(outcome, "file_reference"))
        || contains(s(outcome, "final_url"))
    {
        return true;
    }
    if let Some(seq) = event["event"].as_i64() {
        if format!("#{seq}").contains(needle) {
            return true;
        }
    }
    if let Some(outputs) = outcome["outputs"].as_object() {
        if outputs.keys().any(|name| contains(name)) {
            return true;
        }
    }
    if let Some(attachments) = body["attachments"].as_array() {
        if attachments
            .iter()
            .filter_map(|f| f["name"].as_str())
            .any(contains)
        {
            return true;
        }
    }
    false
}

fn recipient(event: &Value) -> &str {
    if matches!(
        s(event, "kind"),
        "request_message_sent" | "request_review_sent"
    ) {
        s(&event["body"], "to")
    } else {
        s(event, "target")
    }
}

fn captured_files(event: &Value) -> Option<(&str, &serde_json::Map<String, Value>)> {
    if event["kind"] != "tool_result"
        || !matches!(event["body"]["tool"].as_str(), Some("command.local" | "command.run"))
    {
        return None;
    }
    let result = &event["tool_outcome"];
    let receipt = result["receipt"].as_str()?.strip_prefix("command_run:")?;
    let (_, revision) = receipt.rsplit_once('@')?;
    revision.parse::<u64>().ok().filter(|n| *n > 0)?;
    let outputs = result["outputs"].as_object()?;
    if outputs.is_empty() {
        return None;
    }
    Some((result["receipt"].as_str()?, outputs))
}

struct CommandCardSummary {
    program: String,
    full_program: String,
    status: String,
    status_color: Color32,
    lead_output: Option<(String, String, String)>,
    output_count: usize,
    receipt: Option<String>,
}

fn command_card_summary(event: &Value, p: theme::Palette) -> Option<CommandCardSummary> {
    if event["kind"] != "tool_result"
        || !matches!(
            event["body"]["tool"].as_str(),
            Some("command.local" | "command.run")
        )
    {
        return None;
    }
    let result = &event["tool_outcome"];
    let full_program = tool_result::command_program(result).unwrap_or("");
    let program_base = desktop_fmt::short_path_leaf(full_program);
    let program = if program_base.is_empty() {
        String::new()
    } else {
        excerpt(program_base, 24)
    };
    let problem = result["problem"] == true;
    let missing = result["missing_outputs"].as_array().map_or(0, Vec::len);
    let (status, status_color) = if result["timed_out"] == true {
        ("Timed out".to_owned(), PEER_CONCERN_COLOR)
    } else if result["cancelled"] == true {
        ("Cancelled".to_owned(), theme::ACCENT)
    } else if result["process_started"] == false {
        ("Did not start".to_owned(), PEER_CONCERN_COLOR)
    } else if let Some(sig) = result["signal"].as_i64() {
        (format!("Signal {sig}"), PEER_CONCERN_COLOR)
    } else if let Some(code) = result["exit_code"].as_i64() {
        if code == 0 && !problem && missing == 0 {
            ("✓ 0".to_owned(), theme::GREEN)
        } else if code == 0 && missing > 0 {
            (format!("! 0 · {missing} missing"), theme::ACCENT)
        } else {
            (format!("✗ {code}"), PEER_CONCERN_COLOR)
        }
    } else if result["error"]
        .as_str()
        .is_some_and(|e| !e.trim().is_empty())
    {
        ("✗ failed".to_owned(), PEER_CONCERN_COLOR)
    } else {
        let lbl = s(result, "label");
        (
            if lbl.is_empty() {
                "Recorded".to_owned()
            } else {
                lbl.to_owned()
            },
            if problem { PEER_CONCERN_COLOR } else { p.muted },
        )
    };
    let outputs = result["outputs"].as_object();
    let output_count = outputs.map_or(0, |m| m.len());
    let lead_output = outputs.and_then(|m| {
        m.iter().find_map(|(path, meta)| {
            let obj = meta["object"].as_str()?;
            let base = desktop_fmt::short_path_leaf(path);
            Some((excerpt(base, 28), path.clone(), obj.to_owned()))
        })
    });
    let receipt = result["receipt"]
        .as_str()
        .filter(|r| r.starts_with("command_run:"))
        .map(str::to_owned);
    Some(CommandCardSummary {
        program,
        full_program: full_program.to_owned(),
        status,
        status_color,
        lead_output,
        output_count,
        receipt,
    })
}

fn human_file_count(event: &Value) -> usize {
    if event["invocation"].is_null()
        && matches!(s(event, "kind"), "user_message" | "requirements_amended")
    {
        event["body"]["attachments"].as_array().map_or(0, Vec::len)
    } else {
        0
    }
}

fn feedback_reference(event: &Value) -> Option<&str> {
    if event["kind"] == "user_message" && event["invocation"].is_null() {
        event["body"]["delivery"]
            .as_str()
            .filter(|r| r.starts_with("delivery:"))
    } else {
        None
    }
}

pub(super) fn age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        3600..86400 => format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60),
        _ => format!("{}d {}h", seconds / 86400, (seconds % 86400) / 3600),
    }
}

fn format_stream_rate(bps: f32) -> String {
    if !bps.is_finite() || bps < 1.0_f32 {
        "0 B/s".to_owned()
    } else if bps >= 1024.0_f32 {
        format!("{:.1} KB/s", bps / 1024.0_f32)
    } else {
        format!("{:.0} B/s", bps)
    }
}

pub(super) fn foreground_details(ui: &mut Ui, effect: &Value, now: i64) -> Option<String> {
    let request = &effect["foreground"];
    let decision = request["decision"].as_str()?;
    let accepted = request["accepted_at"].as_i64()?;
    let program = request["program"].as_str()?;
    let directory = match request["directory"].as_str() {
        Some("workspace") => "Shared project",
        Some("scratch") => "Scratch directory",
        _ => "Local command",
    };
    ui.add(egui::Label::new(RichText::new(format!("{directory} · {program}")).small()).truncate())
        .on_hover_text(program);
    let deadline = match request["timeout_seconds"].as_u64() {
        Some(s) => format!("Process deadline: {s} s from launch"),
        None if request["timeout_seconds"].is_null() => "No process deadline selected".into(),
        _ => "Process deadline unavailable".into(),
    };
    ui.weak(RichText::new(deadline).small());
    ui.link(RichText::new(format!("Decision accepted {} ago", age(now.saturating_sub(accepted)))).small())
        .on_hover_text(format!("Open the persona's decision at {}. The process may have started later.", time_label(accepted)))
        .clicked().then(|| decision.to_owned())
}

fn humanize_acp_surface(surface: &str) -> &str {
    match surface.trim() {
        "antigravity" => "Antigravity",
        "codex" => "Codex",
        "claude" | "claude_subscription" => "Claude",
        "opencode" => "OpenCode",
        "gemini_cli" => "Gemini CLI",
        "gemini_web_tasks" => "Gemini Tasks",
        "gemini_web_chat" => "Gemini Chat",
        "gemini_web_notebook" => "Gemini Notebook",
        "gemini_web_agent" => "Gemini Agent",
        "browser_envelope" => "Browser",
        other => other,
    }
}

fn workcell_tooltip_live(wc: &stage::model::WorkcellSummary) -> String {
    let sl = wc.surface_label.trim();
    let surface = if !sl.is_empty() {
        sl
    } else if !wc.surface.trim().is_empty() {
        humanize_acp_surface(&wc.surface)
    } else {
        "ACP Workcell"
    };
    let st = wc.status.trim();
    let status = if !st.is_empty() {
        st
    } else if wc.is_active {
        "active"
    } else {
        "completed"
    };
    let mut lines = vec![format!("{surface} · {status}")];
    let mn = wc.model_name.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mi = wc.model_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    match (mn, mi) {
        (Some(name), Some(id)) if !name.eq_ignore_ascii_case(id) => {
            lines.push(format!("Model: {name} ({id})"));
        }
        (Some(name), _) => lines.push(format!("Model: {name}")),
        (None, Some(id)) => lines.push(format!("Model: {id}")),
        (None, None) => {
            if let Some(dm) = wc.display_model().filter(|s| !s.trim().is_empty()) {
                lines.push(format!("Model: {dm}"));
            }
        }
    }
    if !wc.task_id.trim().is_empty() {
        lines.push(format!("Task: {}", wc.task_id.trim()));
    }
    if let Some(bt) = wc.brief_title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("Brief: {}", excerpt(bt, 120)));
    }
    lines.join("\n")
}

pub(super) fn prepared_selection(ui: &mut Ui, call: &Value) {
    let selection = &call["prepared_selection"];
    let (Some(model), Some(effort)) = (selection["model"].as_str(), selection["effort"].as_str()) else { return };
    let route = selection["transport_profile"].as_str().and_then(crate::desktop::providers::transport_label);
    let short_model = design::short_model_badge(model);
    let shown_model = if short_model.trim().is_empty() {
        model
    } else {
        short_model.as_str()
    };
    let shown = format!("{shown_model} · {effort} · {}", route.unwrap_or("Configured provider"));
    let full = format!("{model} · {effort} · {}", route.unwrap_or("Configured provider"));
    ui.add(egui::Label::new(RichText::new(&shown).small()).truncate())
        .on_hover_text(format!("{full}\nSelected at preparation from {}. This is not a provider report.", s(selection, "source")));
}

fn has_recent_bytes(call: &Value, now: i64) -> bool {
    call["stream_bytes"].as_u64().is_some_and(|b| b > 0)
        && call["observed_at"]
            .as_i64()
            .is_some_and(|t| (0..=3).contains(&now.saturating_sub(t)))
}

pub(super) fn call_stage(call: &Value, now: i64, worker: bool) -> &'static str {
    let initializing = call["stage"] == "initialization";
    let recovering = call["stage"] == "context_recovery";
    if call["state"] == "uncertain" {
        return match s(call, "stage") {
            "initialization" => "Initialization outcome unresolved",
            "assessment" => "Assessment outcome unresolved",
            "context_recovery" => "Context recovery outcome unresolved",
            "ordinary" => "Decision outcome unresolved",
            _ => "Call outcome unresolved",
        };
    }
    if !worker {
        return match s(call, "state") {
            "probe_prepared" => "Recorded assessment preparation",
            "prepared" if initializing => "Recorded initialization preparation",
            "prepared" if recovering => "Recorded context recovery preparation",
            "prepared" => "Recorded decision preparation",
            "probe_dispatched" => "Recorded assessment dispatch",
            "dispatched" if initializing => "Recorded initialization dispatch",
            "dispatched" if recovering => "Recorded context recovery dispatch",
            "dispatched" => "Recorded decision dispatch",
            "responded" if initializing => "Recorded initialization response",
            "responded" if recovering => "Recorded context recovery response",
            "responded" => "Recorded response",
            _ => "Recorded model call",
        };
    }
    match s(call, "state") {
        "prepared" if initializing => "Initialization prepared",
        "prepared" if recovering => "Context recovery prepared",
        "prepared" => "Decision prepared",
        "probe_prepared" => "Assessment prepared",
        "responded" if initializing => "Initialization response received",
        "responded" if recovering => "Context recovery response received",
        "responded" => "Response received",
        "probe_dispatched" if has_recent_bytes(call, now) => "Receiving assessment",
        "dispatched" if initializing && has_recent_bytes(call, now) => "Receiving initialization",
        "dispatched" if recovering && has_recent_bytes(call, now) => "Receiving context recovery",
        "dispatched" if has_recent_bytes(call, now) => "Receiving response",
        "probe_dispatched" => "Assessment dispatched",
        "dispatched" if initializing => "Initialization dispatched",
        "dispatched" if recovering => "Context recovery dispatched",
        "dispatched" => "Decision dispatched",
        _ => "Model call",
    }
}

pub(super) fn effect_stage(effect: &Value, worker: bool) -> &'static str {
    match (s(effect, "state"), effect["job"].is_string(), worker) {
        ("uncertain", true, _) => "Job outcome unresolved",
        ("uncertain", false, _) => "Tool outcome unresolved",
        ("dispatched", true, true) => "Background job running",
        ("dispatched", false, true) => "Tool dispatched",
        ("dispatched", true, false) => "Recorded running job",
        ("dispatched", false, false) => "Recorded tool dispatch",
        ("pending", true, _) => "Background job queued",
        ("pending", false, _) => "Tool queued",
        _ => "Tool status",
    }
}

fn paint_pulse_beacon(
    ui: &Ui,
    center: egui::Pos2,
    base_radius: f32,
    color: Color32,
    live: bool,
) {
    let painter = ui.painter();
    if live {
        let phase = (ui.input(|i| i.time) * 1.25_f64).fract() as f32;
        let ring_r = base_radius + 1.0_f32 + phase * 4.2_f32;
        let ring_alpha = (1.0_f32 - phase) * 0.56_f32;
        painter.circle_stroke(
            center,
            ring_r,
            Stroke::new(1.2_f32, color.gamma_multiply(ring_alpha)),
        );
        painter.circle_filled(center, base_radius + 1.4_f32, color.gamma_multiply(0.22_f32));
        ui.ctx()
            .request_repaint_after(super::super::design::calm_animation_interval(80));
    }
    painter.circle_filled(center, base_radius, color);
}

fn live_dot(ui: &mut Ui, color: Color32, live: bool) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(13.0_f32, 13.0_f32), egui::Sense::hover());
    paint_pulse_beacon(ui, r.center(), 3.2_f32, color, live);
}

fn small_text(ui: &mut Ui, text: impl Into<String>) {
    ui.label(
        RichText::new(text)
            .size(12.0_f32)
            .color(theme::palette(ui).muted),
    );
}

fn epoch_badge(ui: &mut Ui, epoch: u64, color: Color32) {
    let p = theme::palette(ui);
    let fill = p.wash(color);
    let ink = p.ink_on(color, fill);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, p.border_for(color)))
        .inner_margin(egui::Margin::symmetric(5, 1))
        .corner_radius(6)
        .show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.add(
                egui::Label::new(design::mono_bold(format!("E{epoch}"), 11.0_f32).color(ink))
                    .selectable(false),
            );
        })
        .response
        .on_hover_text(format!("Active character epoch {epoch}"));
}

fn broadcast_chip(ui: &mut Ui) {
    let p = theme::palette(ui);
    let fill = p.wash(TEAL);
    let ink = p.ink_on(TEAL, fill);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, p.border_for(TEAL)))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .corner_radius(6)
        .show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.add(
                egui::Label::new(design::semibold("Broadcast → all peers", 11.5_f32).color(ink))
                    .selectable(false),
            );
        })
        .response
        .on_hover_text("Room broadcast delivered to all peers in this activity");
}

fn mono_stamp(ui: &mut Ui, text: &str, color: Color32) {
    let p = theme::palette(ui);
    let fill = p.wash(color);
    let ink = p.ink_on(color, fill);
    let rich = design::mono_bold(text, 10.0_f32)
        .extra_letter_spacing(1.0_f32)
        .color(ink);
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.8_f32, p.border_for(color)))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .corner_radius(4);
    let text_size = egui::WidgetText::from(rich.clone())
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size();
    let desired = text_size + frame.total_margin().sum();
    ui.allocate_ui_with_layout(
        desired,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            frame.show(ui, |ui| {
                ui.add(
                    egui::Label::new(rich)
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(false),
                );
            });
        },
    );
}

fn compact_pill(ui: &mut Ui, text: &str, color: Color32, monospace: bool, hover: &str) {
    let p = theme::palette(ui);
    let fill = p.wash(color);
    let ink = p.ink_on(color, fill);
    let mut rich = RichText::new(text).size(11.5_f32).color(ink);
    if monospace {
        rich = rich.monospace();
    }
    let frame = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, p.border_for(color)))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .corner_radius(6);
    let text_size = egui::WidgetText::from(rich.clone())
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size();
    let desired = text_size + frame.total_margin().sum();
    ui.allocate_ui_with_layout(
        desired,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let resp = frame
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(rich)
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                    );
                })
                .response;
            if !hover.is_empty() {
                resp.on_hover_text(hover);
            }
        },
    );
}

fn timeline_timestamp(
    ui: &mut Ui,
    event: &Value,
    seq: i64,
    p: theme::Palette,
    action: &mut Option<EventAction>,
) {
    let stamp = desktop_fmt::clock_hms(event["created"].as_i64().unwrap_or(0));
    let timestamp = ui
        .add(
            egui::Button::new(
                RichText::new(stamp)
                    .monospace()
                    .size(11.0_f32)
                    .color(p.muted),
            )
            .small()
            .frame(false),
        )
        .on_hover_text(format!(
            "Event #{seq} · {} · open saved event",
            s(event, "created_utc")
        ));
    timestamp.context_menu(|ui| {
        ui.small(format!("Event #{seq}"));
        if ui.button("Copy event address").clicked() {
            ui.ctx().copy_text(format!("experience:event-{seq}@1"));
            ui.close();
        }
    });
    if timestamp.clicked() {
        *action = Some(EventAction::Open(format!("experience:event-{seq}@1")));
    }
}

enum SwimlaneAction {
    FocusEvent(i64),
    ReleaseHold,
    FilterPersona(String),
}

fn collapse_object_hashes(text: &str) -> (String, Vec<String>) {
    if !text.contains("object:") {
        return (text.to_owned(), Vec::new());
    }
    let mut out = String::with_capacity(text.len());
    let mut refs: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("object:") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + "object:".len()..];
        let hex_len = after.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
        if hex_len >= 16 {
            let full = &rest[pos..pos + "object:".len() + hex_len];
            out.push_str("object:");
            out.push_str(&after[..8]);
            out.push('…');
            if refs.len() < 4 && !refs.iter().any(|r| r == full) {
                refs.push(full.to_owned());
            }
            rest = &after[hex_len..];
        } else {
            out.push_str("object:");
            rest = after;
        }
    }
    out.push_str(rest);
    (out, refs)
}

fn short_drive_label(key: &str) -> &str {
    match key {
        "exploration" => "Exp",
        "persistence" => "Per",
        "initiative" => "Ini",
        "challenge" => "Chl",
        "verification" => "Ver",
        "detail" => "Det",
        "collaboration" => "Col",
        "integration" => "Int",
        "revision" => "Rev",
        "clarification" | "clarity" => "Clr",
        "assertiveness" => "Asr",
        "warmth" => "Wrm",
        other => other.get(..3).unwrap_or(other),
    }
}

impl App {
    fn causal_swimlane(&self, ui: &mut Ui, has_live_stream: bool) -> Option<SwimlaneAction> {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let width = ui.available_width().clamp(186.0_f32, 360.0_f32);
        let height = 28.0_f32;
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
        let held_seq = self.live_board.hold.map(|h| h.at);
        let focused_person = self.live_board.person.as_str();
        let cache = &self.live_board.swimlane;
        let dialogue_n = cache.dialogue_n;
        let tool_n = cache.tool_n;
        let challenge_n = cache.challenge_n;
        let agreement_n = cache.agreement_n;
        let recent_indices = cache.recent_indices.as_slice();
        let event_at = |i: usize| -> Option<&Value> {
            recent_indices.get(i).and_then(|&ei| self.events.get(ei))
        };

        let has_kbd_focus = response.has_focus();
        let border_col = if has_kbd_focus {
            p.accent
        } else if response.hovered() {
            p.accent.gamma_multiply(0.55_f32)
        } else if held_seq.is_some() {
            p.accent.gamma_multiply(0.42_f32)
        } else {
            p.border
        };
        let border_w = if has_kbd_focus { 1.25_f32 } else { 0.9_f32 };
        let painter = ui.painter();
        painter.rect(
            rect,
            6,
            p.plinth,
            Stroke::new(border_w, border_col),
            egui::StrokeKind::Inside,
        );
        painter.hline(
            (rect.left() + 6.0_f32)..=(rect.right() - 6.0_f32),
            rect.top() + 1.0_f32,
            Stroke::new(0.75_f32, p.specular),
        );

        let count = recent_indices.len();
        let label_txt = if width >= 250.0_f32 {
            format!("PULSE · {count} TURNS")
        } else {
            format!("PULSE · {count}")
        };
        let lbl_col = if has_live_stream { p.ink(TEAL) } else { p.muted };
        let lbl_galley = painter.layout_no_wrap(
            label_txt,
            FontId::monospace(9.5_f32),
            lbl_col,
        );
        let lbl_w = lbl_galley.size().x + 12.0_f32;
        painter.galley(
            egui::pos2(
                rect.left() + 7.0_f32,
                rect.center().y - lbl_galley.size().y * 0.5_f32,
            ),
            lbl_galley,
            lbl_col,
        );
        let div_x = rect.left() + lbl_w + 1.0_f32;
        painter.line_segment(
            [
                egui::pos2(div_x, rect.top() + 5.0_f32),
                egui::pos2(div_x, rect.bottom() - 5.0_f32),
            ],
            Stroke::new(
                0.7_f32,
                if dark {
                    p.hairline
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.62_f32)
                },
            ),
        );

        let inner = egui::Rect::from_min_max(
            egui::pos2((div_x + 5.0_f32).min(rect.right() - 16.0_f32), rect.top() + 4.5_f32),
            egui::pos2(rect.right() - 7.0_f32, rect.bottom() - 4.5_f32),
        );
        let mid_y = inner.center().y;
        painter.hline(
            inner.x_range(),
            mid_y,
            Stroke::new(
                0.6_f32,
                if dark {
                    p.hairline
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.62_f32)
                },
            ),
        );

        let live_tail_w = if has_live_stream { 12.0_f32 } else { 0.0_f32 };
        let track_w = (inner.width() - live_tail_w).max(12.0_f32);
        let slot_w = if count > 0 {
            (track_w / count as f32).clamp(2.6_f32, 6.4_f32)
        } else {
            5.0_f32
        };
        let used_w = slot_w * count as f32;
        let start_x = inner.right() - live_tail_w - used_w;

        let hovered_idx = if count > 0 {
            response.hover_pos().and_then(|pos| {
                if pos.x >= start_x - 2.0_f32 && pos.x <= start_x + used_w + 2.0_f32 {
                    let raw = ((pos.x - start_x) / slot_w).floor();
                    if raw.is_finite() {
                        Some((raw as isize).clamp(0, (count - 1) as isize) as usize)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
        } else {
            None
        };

        for (idx, &ev_idx) in recent_indices.iter().enumerate() {
            let Some(ev) = self.events.get(ev_idx) else {
                continue;
            };
            let x = start_x + idx as f32 * slot_w + slot_w * 0.5_f32;
            let seq = ev["event"].as_i64().unwrap_or(0);
            let is_hovered = hovered_idx == Some(idx);
            let is_held = held_seq == Some(seq);
            let is_future = held_seq.is_some_and(|h| seq > h);
            let actor = s(ev, "actor");
            let matches_person =
                focused_person.is_empty() || actor == focused_person || recipient(ev) == focused_person;

            if idx > 0 && idx % 10 == 0 {
                painter.vline(
                    start_x + idx as f32 * slot_w,
                    (inner.top() + 1.0_f32)..=(inner.bottom() - 1.0_f32),
                    Stroke::new(
                        0.5_f32,
                        if dark {
                            p.hairline.gamma_multiply(0.7_f32)
                        } else {
                            p.border.lerp_to_gamma(p.muted, 0.62_f32)
                        },
                    ),
                );
            }
            if is_hovered {
                let col_rect = egui::Rect::from_min_max(
                    egui::pos2(x - slot_w * 0.55_f32, rect.top() + 2.0_f32),
                    egui::pos2(x + slot_w * 0.55_f32, rect.bottom() - 2.0_f32),
                );
                painter.rect_filled(col_rect, 2.0_f32, p.text.gamma_multiply(0.09_f32));
            }

            let voice = TurnVoice::classify(ev);
            let problem = is_problem_event(ev);
            let base_w = (slot_w - 1.3_f32).clamp(1.8_f32, 3.8_f32);
            let bar_w = if is_hovered || is_held {
                (base_w + 1.1_f32).min(slot_w)
            } else {
                base_w
            };
            let dim = if is_hovered || is_held {
                1.0_f32
            } else if !matches_person {
                0.26_f32
            } else if is_future {
                0.38_f32
            } else {
                1.0_f32
            };

            let (mut col, top, bottom) = match voice {
                TurnVoice::Dialogue => {
                    let hue = if ev["invocation"].is_string() {
                        p.ink(self.color(actor))
                    } else {
                        p.accent
                    };
                    (hue, inner.top() + 0.5_f32, inner.bottom() - 0.5_f32)
                }
                TurnVoice::ToolAction => {
                    let col = if problem {
                        p.ink(PEER_CONCERN_COLOR)
                    } else {
                        p.ink(TEAL)
                            .gamma_multiply(if dark { 0.82_f32 } else { 0.88_f32 })
                    };
                    (col, inner.top() + 3.5_f32, inner.bottom() - 3.5_f32)
                }
                TurnVoice::Challenge => (
                    p.ink(PEER_CONCERN_COLOR),
                    inner.top() + 0.5_f32,
                    inner.bottom() - 0.5_f32,
                ),
                TurnVoice::Agreement => (
                    p.ink(PURPLE),
                    inner.top() + 1.0_f32,
                    inner.bottom() - 1.0_f32,
                ),
                TurnVoice::System => (
                    timeline_accent(ev, p).unwrap_or(p.muted.gamma_multiply(0.58_f32)),
                    mid_y - 3.0_f32,
                    mid_y + 3.0_f32,
                ),
            };
            if dim < 0.99_f32 {
                col = col.gamma_multiply(dim);
            }

            if voice == TurnVoice::Agreement {
                let gap = 1.6_f32;
                let upper = egui::Rect::from_min_max(
                    egui::pos2(x - bar_w * 0.5_f32, top),
                    egui::pos2(x + bar_w * 0.5_f32, (mid_y - gap * 0.5_f32).max(top + 1.5_f32)),
                );
                let lower = egui::Rect::from_min_max(
                    egui::pos2(x - bar_w * 0.5_f32, (mid_y + gap * 0.5_f32).min(bottom - 1.5_f32)),
                    egui::pos2(x + bar_w * 0.5_f32, bottom),
                );
                painter.rect_filled(upper, 1.0_f32, col);
                painter.rect_filled(lower, 1.0_f32, col);
            } else {
                let bar = egui::Rect::from_min_max(
                    egui::pos2(x - bar_w * 0.5_f32, top),
                    egui::pos2(x + bar_w * 0.5_f32, bottom),
                );
                painter.rect_filled(bar, 1.1_f32, col);
                if voice == TurnVoice::Challenge {
                    painter.circle_filled(egui::pos2(x, top + 0.5_f32), 1.6_f32, col);
                }
            }

            if is_held {
                let needle_col = p.accent;
                painter.vline(
                    x,
                    (rect.top() + 1.5_f32)..=(rect.bottom() - 1.5_f32),
                    Stroke::new(1.3_f32, needle_col),
                );
                painter.add(egui::Shape::convex_polygon(
                    vec![
                        egui::pos2(x - 3.2_f32, rect.top() + 1.0_f32),
                        egui::pos2(x + 3.2_f32, rect.top() + 1.0_f32),
                        egui::pos2(x, rect.top() + 4.8_f32),
                    ],
                    needle_col,
                    Stroke::NONE,
                ));
            } else if is_hovered {
                painter.circle_filled(egui::pos2(x, rect.top() + 2.5_f32), 1.8_f32, col);
            }
        }

        if has_live_stream {
            paint_pulse_beacon(
                ui,
                egui::pos2(inner.right() - 4.0_f32, mid_y),
                2.8_f32,
                p.ink(TEAL),
                true,
            );
        }

        let mut action = None;
        let resp = if hovered_idx.is_some() {
            response.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            response
        };
        let can_step_keys = count > 0
            && (has_kbd_focus || resp.hovered() || held_seq.is_some())
            && (!ui.ctx().wants_keyboard_input() || has_kbd_focus)
            && self.dialog.is_none()
            && !egui::Popup::is_any_open(ui.ctx())
            && !self.workspace_find.open
            && ui.ctx().memory(|m| m.top_modal_layer().is_none());
        if can_step_keys {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)) {
                let target_idx = match held_seq {
                    Some(h) => recent_indices
                        .iter()
                        .position(|&ei| {
                            self.events
                                .get(ei)
                                .and_then(|e| e["event"].as_i64())
                                .unwrap_or(0)
                                >= h
                        })
                        .unwrap_or(count.saturating_sub(1))
                        .saturating_sub(1),
                    None => count.saturating_sub(2),
                };
                if let Some(seq) = event_at(target_idx).and_then(|e| e["event"].as_i64()) {
                    action = Some(SwimlaneAction::FocusEvent(seq));
                }
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight))
            {
                if let Some(h) = held_seq {
                    let cur_idx = recent_indices.iter().rposition(|&ei| {
                        self.events
                            .get(ei)
                            .and_then(|e| e["event"].as_i64())
                            .unwrap_or(0)
                            <= h
                    });
                    match cur_idx {
                        Some(idx) if idx + 1 < count => {
                            if let Some(seq) = event_at(idx + 1).and_then(|e| e["event"].as_i64()) {
                                action = Some(SwimlaneAction::FocusEvent(seq));
                            }
                        }
                        _ => {
                            action = Some(SwimlaneAction::ReleaseHold);
                        }
                    }
                }
            } else if held_seq.is_some()
                && has_kbd_focus
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                action = Some(SwimlaneAction::ReleaseHold);
            }
        }
        if let Some(ev) = hovered_idx.and_then(event_at) {
            let seq = ev["event"].as_i64().unwrap_or(0);
            let actor = s(ev, "actor");
            let is_persona = ev["invocation"].is_string()
                && !(actor == "runtime" && operator_desk::author(ev).is_none());
            if resp.clicked() {
                resp.request_focus();
                action = Some(if held_seq == Some(seq) {
                    SwimlaneAction::ReleaseHold
                } else {
                    SwimlaneAction::FocusEvent(seq)
                });
            } else if resp.secondary_clicked() && is_persona {
                resp.request_focus();
                action = Some(SwimlaneAction::FilterPersona(actor.to_owned()));
            }
            let who = self.event_author(ev);
            let heading = self.event_heading(ev);
            let stamp = time_label(ev["created"].as_i64().unwrap_or(0));
            let mut tip = format!("Event #{seq} · {stamp}\n{who}");
            if !heading.is_empty() {
                tip.push_str(&format!(" · {heading}"));
            }
            if is_persona {
                if let Some((_, tip_str, _)) = self
                    .live_board
                    .stance_whispers
                    .lookup(s(ev, "invocation"), actor)
                {
                    tip.push_str(&format!("\nStance: {tip_str}"));
                }
            }
            let body_txt = event_text(ev).trim();
            if !body_txt.is_empty() {
                tip.push_str(&format!("\n{}", excerpt(body_txt, 92)));
            }
            if held_seq == Some(seq) {
                tip.push_str("\nClick to return to live latest · ←/→ step turns");
            } else {
                tip.push_str(&format!("\nClick to jump & focus #{seq} · ←/→ step turns"));
            }
            if is_persona {
                tip.push_str(&format!(" · Right-click to filter {who}"));
            }
            resp.on_hover_text(tip);
        } else {
            let latest_seq = count
                .checked_sub(1)
                .and_then(event_at)
                .and_then(|e| e["event"].as_i64())
                .map(|s| format!(" · latest #{s}"))
                .unwrap_or_default();
            resp.on_hover_text(format!(
                "Causal turn scrub-bar (last {} recorded events{})\n{} dialogue · {} tools · {} challenges · {} agreements\nHover to inspect · Click to jump · ←/→ step turns",
                count,
                latest_seq,
                dialogue_n,
                tool_n,
                challenge_n,
                agreement_n,
            ));
        }
        action
    }

    pub(super) fn has_resumable_participants(&self) -> bool {
        let open = self
            .records("work")
            .iter()
            .any(|r| r["body"]["id"] == self.work && r["body"]["phase"] == "open");
        if !open {
            return false;
        }
        self.records("participation").iter().any(|r| {
            r["body"]["work"] == self.work
                && matches!(
                    dialogs::RecipientState::read(r, true),
                    Some(dialogs::RecipientState::Review(_))
                )
                && !self
                    .snapshot
                    .active
                    .iter()
                    .any(|call| call["work"] == self.work && call["actor"] == r["body"]["persona"])
        })
    }

    pub(super) fn show_activity_view(&mut self, ui: &mut Ui) -> bool {
        self.live_board.select_scope(&self.work);
        let p = theme::palette(ui);
        let available = ui.available_width();
        let compact_tabs = available < 580.0_f32;
        let mut tabs: Vec<(View, &str, Option<usize>)> = vec![
            (View::Live, if compact_tabs { "Live" } else { "Live stream" }, None),
            (View::Work, if compact_tabs { "Brief" } else { "Brief & files" }, None),
            (
                View::Journal,
                if compact_tabs { "Journal" } else { "Decision journal" },
                None,
            ),
        ];
        if !self.work.is_empty() {
            let open = self
                .home_index
                .activity(&self.work)
                .is_some_and(|a| a.phase == "open");
            let work_scope = format!("work:{}", self.work);
            let mut work_members: BTreeSet<&str> = BTreeSet::new();
            let mut waiting_n = 0usize;
            for r in self.records("participation") {
                if r["body"]["work"] == self.work {
                    if let Some(pid) = r["body"]["persona"].as_str().filter(|p| !p.is_empty()) {
                        work_members.insert(pid);
                    }
                    if open && work_status::current_wait(&r["body"]) {
                        waiting_n += 1;
                    }
                }
            }
            let paused_n = self
                .records("controls")
                .iter()
                .filter(|c| {
                    if c["state"] == "running" {
                        return false;
                    }
                    let scope = s(c, "scope");
                    !scope.starts_with("job:")
                        && (scope == "global"
                            || scope == "admission"
                            || scope == work_scope
                            || scope
                                .strip_prefix("persona:")
                                .is_some_and(|pid| work_members.contains(pid)))
                })
                .count();
            let status_badge = waiting_n.saturating_add(paused_n);
            tabs.push((
                View::Status,
                if compact_tabs { "Status" } else { "Work status" },
                (status_badge > 0).then_some(status_badge),
            ));
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
            design::segmented_tabs(
                ui,
                ("activity-view-tabs", &self.work),
                &mut self.live_board.view,
                &tabs,
                Some(p.accent),
            );
            let mut earlier = |ui: &mut Ui| {
                if ui
                    .add_enabled(!self.work.is_empty(), egui::Button::new("Earlier work…").small())
                    .on_hover_text("Inspect files and deliveries from earlier activities")
                    .clicked()
                {
                    let work = self.work.clone();
                    self.open_sources(ui.ctx(), &work, None);
                }
            };
            if available >= 760.0_f32 {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), earlier);
            } else {
                earlier(ui);
            }
        });
        ui.add_space(4.0_f32);
        match self.live_board.view {
            View::Work => false,
            View::Live => { self.studio_live(ui); true }
            View::Journal => { self.decision_journal(ui); true }
            View::Status => { self.activity_work_status(ui); true }
        }
    }

    pub(super) fn studio_live(&mut self, ui: &mut Ui) {
        if self.work.is_empty() {
            if self.snapshot.status.is_null() {
                ui.weak("Loading activities…");
            } else {
                self.activity_overview(ui);
            }
            return;
        }
        let now = ai_personas::neural::now();
        self.live_board.observe(&self.snapshot.active, &self.runner_observation);
        let participations = self.snapshot.status["participation"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        self.live_board.stance_whispers.sync(
            &self.work,
            (self.snapshot_generation, self.decisions_generation),
            &self.character_decisions,
            participations,
            &self.snapshot.evaluations,
            &self.snapshot.characters,
        );
        let people = self.live_people();
        let wide_heading = ui.available_width() >= WIDE && ui.available_height() >= 300.0_f32;
        self.live_heading(ui, &people, now, wide_heading);

        // A pinned, wrapping composer can consume the entire timeline on a
        // short desk. Give the same addressed drafts their own pane there.
        let short = ui.available_height() < 260.0_f32;
        let wide = !short && ui.available_width() >= WIDE;
        if std::mem::take(&mut self.live_board.message_requested) && short {
            self.live_board.pane = Pane::Message;
        }
        if !short {
            if self.live_board.pane == Pane::Message {
                self.live_board.pane = Pane::Timeline;
            }
            egui::TopBottomPanel::bottom("live-message-composer")
                .frame(egui::Frame::new().inner_margin(egui::Margin {
                    top: 4,
                    ..Default::default()
                }))
                .default_height(84.0_f32)
                .resizable(false)
                .show_separator_line(false)
                .show_inside(ui, |ui| self.live_composer(ui));
        }
        // Clip the reading panes even when a reply grows between frames.
        ui.set_clip_rect(ui.clip_rect().intersect(ui.available_rect_before_wrap()));
        if wide {
            let width = (ui.available_width() * 0.27_f32).clamp(256.0_f32, 322.0_f32);
            egui::SidePanel::right("live-people-panel")
                .exact_width(width)
                .resizable(false)
                .show_separator_line(false)
                .frame(egui::Frame::new().inner_margin(egui::Margin {
                    left: 10,
                    ..Default::default()
                }))
                .show_inside(ui, |ui| self.live_roster(ui, &people, now));
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.live_board.pane, Pane::Timeline, "Live stream");
                ui.selectable_value(
                    &mut self.live_board.pane,
                    Pane::People,
                    format!("Ensemble & tools  {}", people.len()),
                );
                if short {
                    let label = self
                        .live_composer
                        .selected_status(&self.work)
                        .map_or_else(|| "Message".into(), |s| format!("Message · {s}"));
                    ui.selectable_value(&mut self.live_board.pane, Pane::Message, label);
                }
            });
            ui.add_space(3.0_f32);
        }
        if short && self.live_board.pane == Pane::Message {
            egui::ScrollArea::vertical()
                .id_salt(("live-message-pane", &self.work))
                .show(ui, |ui| self.live_composer(ui));
        } else if wide || self.live_board.pane == Pane::Timeline {
            self.live_timeline(ui, wide);
        } else {
            self.live_roster(ui, &people, now);
        }
    }

    fn live_heading(&mut self, ui: &mut Ui, people: &[String], now: i64, wide: bool) {
        self.live_board
            .swimlane
            .sync(&self.work, self.cursor, &self.events);
        let p = theme::palette(ui);
        let ended = self
            .records("work")
            .iter()
            .any(|r| r["body"]["id"] == self.work && r["body"]["phase"] == "dissolved");
        let open_activity = !ended
            && self
                .records("work")
                .iter()
                .any(|r| r["body"]["id"] == self.work && r["body"]["phase"] == "open");
        let following = self
            .following
            .as_ref()
            .is_some_and(|(work, _)| work.as_deref().is_none_or(|w| w == self.work));
        let whole_workspace = self.following.as_ref().is_some_and(|(work, _)| work.is_none());
        let runner_seen = matches!(&self.runner_observation, RunnerObservation::Observed { .. });
        let worker = |record: &Value| self.runner_observation.has_worker(s(record, "work"), s(record, "actor"));
        let (calls, retained): (Vec<_>, Vec<_>) = self
            .snapshot
            .active
            .iter()
            .filter(|c| c["work"] == self.work)
            .partition(|c| worker(c));
        let effects: Vec<_> = self
            .snapshot
            .active_effects
            .iter()
            .filter(|e| e["work"] == self.work)
            .collect();
        let working: Vec<_> = effects
            .iter()
            .filter(|e| e["state"] == "dispatched" && worker(e))
            .collect();
        let recorded_tools = effects.iter().filter(|e| e["state"] == "dispatched" && !worker(e)).count();
        let queued = effects.iter().filter(|e| e["state"] == "pending").count();
        let uncertain = effects.iter().any(|e| e["state"] == "uncertain")
            || self.snapshot.uncertain_calls.iter().any(|c| c["work"] == self.work);
        let blocked = self.records("controls").iter().find(|control| {
            let scope = s(control, "scope");
            control["state"] != "running"
                && (matches!(scope, "admission" | "global") || scope.strip_prefix("work:") == Some(self.work.as_str()))
        }).map(|c| (s(c,"scope").to_owned(), s(c,"state").to_owned(), s(c,"reason").to_owned()));
        let waiting_count = self
            .records("participation")
            .iter()
            .filter(|r| open_activity && r["body"]["work"] == self.work && work_status::current_wait(&r["body"]))
            .count();
        let stopped_count = self
            .records("participation")
            .iter()
            .filter(|r| open_activity && r["body"]["work"] == self.work && work_status::current_stop(&r["body"]))
            .count();
        let paused_personas: Vec<(String, bool)> = people
            .iter()
            .filter_map(|id| {
                self.records("controls")
                    .iter()
                    .find(|c| {
                        c["state"] != "running"
                            && s(c, "scope").strip_prefix("persona:") == Some(id.as_str())
                    })
                    .map(|c| (id.clone(), s(c, "state") == "canceled"))
            })
            .collect();
        let stream = calls
            .iter()
            .filter(|c| has_recent_bytes(c, now))
            .max_by_key(|c| c["observed_at"].as_i64());
        let total_bps: f32 = calls
            .iter()
            .map(|c| self.live_call_bps(s(c, "actor"), s(c, "id")))
            .filter(|v| v.is_finite() && *v > 0.0_f32)
            .sum();
        let has_live_stream = stream.is_some() || !calls.is_empty() || !working.is_empty();
        let (state, state_tint) = if let Some(call) = stream {
            let text = if calls.len() > 1 && total_bps > 0.0_f32 {
                format!(
                    "Streaming · {} live · {}",
                    calls.len(),
                    format_stream_rate(total_bps.max(1.0_f32))
                )
            } else if total_bps > 0.0_f32 {
                format!(
                    "Streaming · {} · {} · {}",
                    self.label(s(call, "actor")),
                    format_stream_rate(total_bps.max(1.0_f32)),
                    desktop_fmt::format_bytes(call["stream_bytes"].as_u64().unwrap_or(0))
                )
            } else {
                format!(
                    "Streaming · {} · {}",
                    self.label(s(call, "actor")),
                    desktop_fmt::format_bytes(call["stream_bytes"].as_u64().unwrap_or(0))
                )
            };
            (text, TEAL)
        } else if !calls.is_empty() {
            let call = calls[0];
            (
                if calls.len() == 1 {
                    format!(
                        "{} · {}",
                        self.label(s(call, "actor")),
                        call_stage(call, now, true)
                    )
                } else {
                    format!("{} active model calls", calls.len())
                },
                TEAL,
            )
        } else if let Some(effect) = working.first() {
            (
                if working.len() == 1 {
                    format!("{} · {}", self.label(s(effect, "actor")), effect_stage(effect, true))
                } else {
                    format!("{} tools dispatched", working.len())
                },
                TEAL,
            )
        } else if uncertain {
            ("Unresolved outcome".into(), theme::ACCENT)
        } else if let Some((_, control, _)) = &blocked {
            (format!("Scheduling {control}"), PEER_CONCERN_COLOR)
        } else if !paused_personas.is_empty() {
            let any_canceled = paused_personas.iter().any(|(_, c)| *c);
            let label = if any_canceled {
                counted(
                    paused_personas.len() as u64,
                    "persona held (canceled)",
                    "personas held (canceled)",
                )
            } else {
                counted(
                    paused_personas.len() as u64,
                    "persona paused",
                    "personas paused",
                )
            };
            (label, PEER_CONCERN_COLOR)
        } else if waiting_count > 0 && stopped_count > 0 {
            (
                format!("{waiting_count} waiting · {stopped_count} stopped"),
                theme::ACCENT,
            )
        } else if waiting_count > 0 {
            (
                format!(
                    "{} waiting",
                    counted(waiting_count as u64, "persona", "personas")
                ),
                theme::ACCENT,
            )
        } else if stopped_count > 0 {
            (
                format!(
                    "{} stopped",
                    counted(stopped_count as u64, "persona", "personas")
                ),
                p.muted,
            )
        } else if !retained.is_empty() {
            (
                if retained.len() == 1 {
                    call_stage(retained[0], now, false).into()
                } else {
                    format!("{} recorded model calls", retained.len())
                },
                p.muted,
            )
        } else if recorded_tools > 0 {
            (
                counted(recorded_tools as u64, "recorded tool dispatch", "recorded tool dispatches"),
                p.muted,
            )
        } else if queued > 0 {
            (
                format!("{} queued", desktop_fmt::counted(queued as u64, "tool", "tools")),
                p.muted,
            )
        } else if ended {
            ("Activity ended".into(), p.muted)
        } else if runner_seen {
            // A different Studio window may own the listener. Report its scope,
            // not whether this particular window started it.
            (self.runner_status_text(), TEAL)
        } else {
            ("Ready · quiet".into(), p.muted)
        };
        let state_ink = p.ink(state_tint);

        let mut filter_person: Option<String> = None;
        let mut enable_scope: Option<String> = None;
        let mut set_work_control: Option<(&'static str, &'static str)> = None;
        let mut review_choice = None;
        let mut swimlane_action: Option<SwimlaneAction> = None;
        let can_review = self.dialog.is_none() && !self.busy;

        let workers_active = !calls.is_empty() || !working.is_empty() || following || runner_seen;
        let has_resumable = blocked.is_none() && self.has_resumable_participants();
        let quiescent_with_blockers = !workers_active
            && (waiting_count > 0 || stopped_count > 0 || has_resumable);
        let ribbon = egui::Frame::new()
            .fill(p.header)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(8)
            .inner_margin(egui::Margin {
                left: 12,
                right: 10,
                top: 5,
                bottom: 5,
            })
            .show(ui, |ui| {
                let ribbon_w = ui
                    .available_width()
                    .min(ui.clip_rect().width())
                    .max(120.0_f32);
                ui.set_min_width(ribbon_w);
                ui.set_max_width(ribbon_w);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    live_dot(ui, state_ink, has_live_stream);
                    let status_resp = ui.label(
                        design::semibold(&state, 12.5_f32).color(state_ink),
                    );
                    if let Some((_, _, reason)) = &blocked {
                        status_resp.on_hover_text(reason);
                    }
                    ui.separator();
                    self.live_shortcuts(ui, people);
                    if let Some((scope, ctrl_state, _)) = &blocked {
                        let is_canceled = ctrl_state == "canceled";
                        if ui
                            .add_enabled(
                                !self.busy,
                                egui::Button::new(
                                    RichText::new("Resume scheduling")
                                        .size(12.0_f32)
                                        .color(p.ink(PEER_CONCERN_COLOR)),
                                )
                                .small(),
                            )
                            .on_hover_text(format!("Set {scope} scheduling back to running"))
                            .clicked()
                        {
                            enable_scope = Some(scope.clone());
                        }
                        if !ended
                            && !is_canceled
                            && ui
                                .add_enabled(
                                    !self.busy,
                                    egui::Button::new(
                                        RichText::new("Cancel")
                                            .size(12.0_f32)
                                            .color(p.ink(PEER_CONCERN_COLOR)),
                                    )
                                    .small(),
                                )
                                .on_hover_text(
                                    "Cancel scheduling for this activity and abort in-flight work",
                                )
                                .clicked()
                        {
                            set_work_control = Some((
                                "canceled",
                                "Operator canceled activity scheduling in Live Command Room",
                            ));
                        }
                    } else if let Some((first_paused, _)) = paused_personas.first() {
                        let label = if paused_personas.len() == 1 {
                            format!("Enable {}", self.label(first_paused))
                        } else {
                            format!(
                                "Enable {} (+{})",
                                self.label(first_paused),
                                paused_personas.len() - 1
                            )
                        };
                        if ui
                            .add_enabled(
                                !self.busy,
                                egui::Button::new(
                                    RichText::new(label)
                                        .size(12.0_f32)
                                        .color(p.ink(PEER_CONCERN_COLOR)),
                                )
                                .small(),
                            )
                            .on_hover_text("Re-enable scheduling for held persona")
                            .clicked()
                        {
                            enable_scope = Some(format!("persona:{first_paused}"));
                        }
                    }
                    if !ended && blocked.is_none() {
                        if workers_active {
                            if ui
                                .add_enabled(
                                    !self.busy,
                                    egui::Button::new(
                                        RichText::new("Pause")
                                            .size(12.0_f32)
                                            .color(p.ink(theme::ACCENT)),
                                    )
                                    .small(),
                                )
                                .on_hover_text(
                                    "Pause scheduling for this activity (in-flight calls settle)",
                                )
                                .clicked()
                            {
                                set_work_control = Some((
                                    "paused",
                                    "Operator paused activity scheduling in Live Command Room",
                                ));
                            }
                            if ui
                                .add_enabled(
                                    !self.busy,
                                    egui::Button::new(
                                        RichText::new("Cancel")
                                            .size(12.0_f32)
                                            .color(p.ink(PEER_CONCERN_COLOR)),
                                    )
                                    .small(),
                                )
                                .on_hover_text(
                                    "Cancel scheduling for this activity and abort in-flight work",
                                )
                                .clicked()
                            {
                                set_work_control = Some((
                                    "canceled",
                                    "Operator canceled activity scheduling in Live Command Room",
                                ));
                            }
                        } else {
                            // Tuck idle Pause/Cancel cleanly when 0 workers are running
                            ui.menu_button(
                                RichText::new("⋯").size(12.5_f32).color(p.muted),
                                |ui| {
                                    ui.label(
                                        RichText::new("Scheduling controls")
                                            .small()
                                            .color(p.muted),
                                    );
                                    if ui
                                        .add_enabled(!self.busy, egui::Button::new("Pause activity"))
                                        .on_hover_text(
                                            "Pause scheduling for this activity (in-flight calls settle)",
                                        )
                                        .clicked()
                                    {
                                        set_work_control = Some((
                                            "paused",
                                            "Operator paused activity scheduling in Live Command Room",
                                        ));
                                        ui.close();
                                    }
                                    if ui
                                        .add_enabled(
                                            !self.busy,
                                            egui::Button::new(
                                                RichText::new("Cancel activity")
                                                    .color(p.ink(PEER_CONCERN_COLOR)),
                                            ),
                                        )
                                        .on_hover_text(
                                            "Cancel scheduling for this activity and abort in-flight work",
                                        )
                                        .clicked()
                                    {
                                        set_work_control = Some((
                                            "canceled",
                                            "Operator canceled activity scheduling in Live Command Room",
                                        ));
                                        ui.close();
                                    }
                                },
                            )
                            .response
                            .on_hover_text("Activity scheduling controls (Pause / Cancel)");
                        }
                    }
                    if has_resumable {
                        let resume_resp = if quiescent_with_blockers {
                            ui.add_enabled_ui(!self.busy && self.dialog.is_none(), |ui| {
                                theme::tinted_btn(ui, "Resume all…", theme::ACCENT)
                            })
                            .inner
                        } else {
                            ui.add_enabled(
                                !self.busy && self.dialog.is_none(),
                                egui::Button::new(RichText::new("Resume all…").size(12.0_f32))
                                    .small(),
                            )
                        };
                        if resume_resp
                            .on_hover_text(
                                "Review everyone waiting or stopped in this activity before requesting new decisions.",
                            )
                            .on_disabled_hover_text(
                                "Finish the current action or close its form first.",
                            )
                            .clicked()
                        {
                            self.review_resume_all();
                        }
                    }
                    if following {
                        if ui
                            .small_button(if whole_workspace {
                                "Finish workspace run"
                            } else {
                                "Finish run"
                            })
                            .on_hover_text(
                                "Finish admitted work and release the current listener",
                            )
                            .clicked()
                        {
                            self.finish_following();
                        }
                    } else if !ended && blocked.is_none() && !self.running && !runner_seen {
                        let run_resp = if quiescent_with_blockers {
                            ui.add_enabled_ui(self.can_start_run(), |ui| {
                                theme::ghost_btn(ui, "Run workspace")
                            })
                            .inner
                        } else {
                            ui.add_enabled(
                                self.can_start_run(),
                                theme::primary("Run workspace"),
                            )
                        };
                        if run_resp
                            .on_hover_text(
                                "Run eligible turns across this workspace and listen for live updates",
                            )
                            .clicked()
                        {
                            self.start_follow(ui.ctx(), None);
                        }
                    }
                    if wide && ui.available_width() >= 180.0_f32 {
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                swimlane_action = self.causal_swimlane(ui, has_live_stream);
                            },
                        );
                    }
                });

                if !wide && !people.is_empty() {
                    ui.add_space(6.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                        ui.label(
                            RichText::new("ENSEMBLE")
                                .monospace()
                                .size(10.0_f32)
                                .extra_letter_spacing(0.9_f32)
                                .color(p.muted),
                        );
                        for person in people {
                            let name = self.label(person).to_owned();
                            let hue = self.color(person);
                            let filtered = self.live_board.person == *person;
                            let has_worker =
                                self.runner_observation.has_worker(&self.work, person);
                            let active_call = self.snapshot.active.iter().find(|c| {
                                c["work"] == self.work && c["actor"] == *person
                            });
                            let active_effect = self.snapshot.active_effects.iter().find(|e| {
                                e["work"] == self.work
                                    && e["actor"] == *person
                                    && e["state"] == "dispatched"
                            });
                            let is_active = has_worker
                                || active_call.is_some()
                                || active_effect.is_some();
                            let is_paused = paused_personas.iter().any(|(id, _)| id == person);
                            let part_rec = self.records("participation").iter().find(|r| {
                                r["body"]["work"] == self.work && r["body"]["persona"] == *person
                            });
                            let continuation_kind = part_rec
                                .map(|r| s(&r["body"]["continuation"], "kind"))
                                .unwrap_or("");
                            let is_waiting = open_activity
                                && part_rec.is_some_and(|r| work_status::current_wait(&r["body"]));
                            let beacon = if is_active {
                                p.ink(TEAL)
                            } else if is_paused {
                                p.ink(PEER_CONCERN_COLOR)
                            } else if is_waiting {
                                p.ink(theme::ACCENT)
                            } else {
                                p.muted.gamma_multiply(0.7_f32)
                            };
                            let epoch = self
                                .records("personas")
                                .iter()
                                .find(|r| s(&r["body"], "id") == *person)
                                .and_then(|r| r["body"]["epoch"].as_u64())
                                .filter(|&e| e > 0);
                            let rev_state = part_rec
                                .and_then(|r| dialogs::RecipientState::read(r, open_activity));
                            let chip_fill = if filtered { p.wash(hue) } else { p.panel };
                            let chip_ink = p.ink_on(hue, chip_fill);
                            let chip_stroke = if filtered {
                                Stroke::new(1.0_f32, p.border_for(hue))
                            } else {
                                Stroke::new(0.8_f32, p.border)
                            };
                            egui::Frame::new()
                                .fill(chip_fill)
                                .stroke(chip_stroke)
                                .corner_radius(6)
                                .inner_margin(egui::Margin::symmetric(6, 3))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                                        let (sig_rect, sig_resp) = ui.allocate_exact_size(
                                            egui::Vec2::splat(20.0_f32),
                                            egui::Sense::click(),
                                        );
                                        self.paint_persona_sigil(
                                            ui,
                                            sig_rect,
                                            person,
                                            Some(self.work.as_str()),
                                        );
                                        let state_tip = self.persona_state(person);
                                        let name_resp = ui
                                            .add(
                                                egui::Label::new(
                                                    design::semibold(&name, 12.5_f32).color(
                                                        if filtered { chip_ink } else { p.text },
                                                    ),
                                                )
                                                .selectable(false)
                                                .sense(egui::Sense::click()),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!(
                                                "{name} · {state_tip}\nClick to filter live stream"
                                            ));
                                        if sig_resp
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!(
                                                "{name} · {state_tip}\nClick to filter live stream"
                                            ))
                                            .clicked()
                                            || name_resp.clicked()
                                        {
                                            filter_person = Some(person.clone());
                                        }
                                        if let Some(ep) = epoch {
                                            ui.label(
                                                design::mono_bold(format!("E{ep}"), 10.5_f32)
                                                    .color(chip_ink),
                                            );
                                        }
                                        let (dot_r, dot_resp) = ui.allocate_exact_size(
                                            egui::vec2(10.0_f32, 12.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        paint_pulse_beacon(
                                            ui,
                                            dot_r.center(),
                                            2.9_f32,
                                            beacon,
                                            has_worker,
                                        );
                                        dot_resp.on_hover_text(&state_tip);

                                        if has_worker {
                                            if let Some(call) = active_call {
                                                let bytes =
                                                    call["stream_bytes"].as_u64().unwrap_or(0);
                                                let bps = self.live_call_bps(person, s(call, "id"));
                                                if bps > 0.0_f32 {
                                                    let rate_lbl =
                                                        format_stream_rate(bps.max(1.0_f32));
                                                    ui.label(
                                                        design::mono_bold(&rate_lbl, 10.0_f32)
                                                            .color(p.ink(TEAL)),
                                                    )
                                                    .on_hover_text(format!(
                                                        "{} · {rate_lbl} · {} B streamed",
                                                        call_stage(call, now, true),
                                                        desktop_fmt::format_count(bytes),
                                                    ));
                                                } else if bytes > 0 {
                                                    ui.label(
                                                        RichText::new(desktop_fmt::format_bytes(
                                                            bytes,
                                                        ))
                                                        .monospace()
                                                        .size(10.0_f32)
                                                        .color(p.ink(TEAL)),
                                                    )
                                                    .on_hover_text(format!(
                                                        "{} · {} B streamed",
                                                        call_stage(call, now, true),
                                                        desktop_fmt::format_count(bytes),
                                                    ));
                                                }
                                            } else if let Some(eff) = active_effect {
                                                let tool = s(eff, "tool");
                                                let tag = tool
                                                    .rsplit('.')
                                                    .next()
                                                    .filter(|t| !t.is_empty())
                                                    .unwrap_or("tool");
                                                ui.label(
                                                    RichText::new(excerpt(tag, 10))
                                                        .monospace()
                                                        .size(10.0_f32)
                                                        .color(p.ink(TEAL)),
                                                )
                                                .on_hover_text(format!(
                                                    "{} · {tool}",
                                                    effect_stage(eff, true),
                                                ));
                                            }
                                        }

                                        if is_paused {
                                            if ui
                                                .add_enabled(
                                                    !self.busy,
                                                    egui::Button::new(
                                                        RichText::new("Enable")
                                                            .size(11.0_f32)
                                                            .color(p.ink(PEER_CONCERN_COLOR)),
                                                    )
                                                    .small(),
                                                )
                                                .on_hover_text(format!(
                                                    "Re-enable paused scheduling for {name}"
                                                ))
                                                .clicked()
                                            {
                                                enable_scope = Some(format!("persona:{person}"));
                                            }
                                        } else if let Some(dialogs::RecipientState::Review(choice)) =
                                            rev_state
                                        {
                                            let action_lbl = if continuation_kind == "wait" {
                                                "Wake…"
                                            } else {
                                                "Resume…"
                                            };
                                            if ui
                                                .add_enabled(
                                                    can_review,
                                                    egui::Button::new(
                                                        RichText::new(action_lbl)
                                                            .size(11.0_f32)
                                                            .color(p.ink(theme::ACCENT)),
                                                    )
                                                    .small(),
                                                )
                                                .on_hover_text(format!(
                                                    "Review {name}’s chosen continuation and wake/resume"
                                                ))
                                                .clicked()
                                            {
                                                review_choice = Some(choice);
                                            }
                                        }
                                    });
                                });
                        }
                        if ui.available_width() >= 160.0_f32 {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    swimlane_action = self.causal_swimlane(ui, has_live_stream);
                                },
                            );
                        }
                    });
                }
            });
        let r = ribbon.response.rect.shrink(1.0_f32);
        if r.height() > 14.0_f32 {
            ui.painter().rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(r.left() + 1.5_f32, r.top() + 6.0_f32),
                    egui::pos2(r.left() + 4.0_f32, r.bottom() - 6.0_f32),
                ),
                1.5_f32,
                state_ink,
            );
        }

        if let Some(pid) = filter_person {
            if self.live_board.person == pid {
                self.live_board.person.clear();
            } else {
                self.live_board.person = pid;
                self.live_board.pane = Pane::Timeline;
            }
            self.live_board.reset_filter();
        }
        match swimlane_action {
            Some(SwimlaneAction::FocusEvent(seq)) => {
                let work = self.work.clone();
                self.live_board.show_event(&work, seq, self.cursor);
                self.live_board.jump_to_latest = true;
            }
            Some(SwimlaneAction::ReleaseHold) => {
                self.live_board.hold = None;
                self.live_board.jump_to_latest = true;
            }
            Some(SwimlaneAction::FilterPersona(pid)) => {
                if self.live_board.person == pid {
                    self.live_board.person.clear();
                } else {
                    self.live_board.person = pid;
                    self.live_board.pane = Pane::Timeline;
                }
                self.live_board.reset_filter();
            }
            None => {}
        }
        if let Some(scope) = enable_scope {
            self.command(
                ui.ctx(),
                Command::Control {
                    scope: scope.clone(),
                    state: "running".into(),
                    reason: format!("Operator enabled scheduling for {scope} in Live Command Room"),
                },
            );
        } else if let Some((state, reason)) = set_work_control {
            self.command(
                ui.ctx(),
                Command::Control {
                    scope: format!("work:{}", self.work),
                    state: state.into(),
                    reason: reason.into(),
                },
            );
        }
        if let Some(choice) = review_choice {
            self.review_continuation(choice);
        }
        ui.add_space(6.0_f32);
    }

    fn live_shortcuts(&mut self, ui: &mut Ui, people: &[String]) {
        let requests: Vec<(String, String, String, String)> = self
            .records("human_requests")
            .iter()
            .filter(|r| {
                r["body"]["work"] == self.work
                    && matches!(s(&r["body"], "state"), "open" | "in_progress")
            })
            .map(|r| {
                let body = &r["body"];
                (
                    s(&r["reference"], "id").to_owned(),
                    self.label(s(body, "requester")).to_owned(),
                    excerpt(s(body, "title"), 54),
                    s(body, "action").to_owned(),
                )
            })
            .collect();
        let work_scope = format!("work:{}", self.work);
        let paused: Vec<(String, String, String)> = self
            .records("controls")
            .iter()
            .filter(|c| {
                if c["state"] == "running" {
                    return false;
                }
                let scope = s(c, "scope");
                !scope.starts_with("job:")
                    && (scope == "global"
                        || scope == "admission"
                        || scope == work_scope
                        || scope
                            .strip_prefix("persona:")
                            .is_some_and(|pid| people.iter().any(|p| p == pid)))
            })
            .map(|c| {
                let scope = s(c, "scope");
                let is_canceled = s(c, "state") == "canceled";
                let verb = if is_canceled { "canceled" } else { "paused" };
                let label = if scope == "global" {
                    format!("All scheduling {verb}")
                } else if scope == "admission" {
                    if is_canceled {
                        "New calls canceled".to_owned()
                    } else {
                        "Draining (new calls paused)".to_owned()
                    }
                } else if let Some(pid) = scope.strip_prefix("persona:") {
                    format!("{} {verb}", self.label(pid))
                } else if scope == work_scope {
                    format!("Activity scheduling {verb}")
                } else {
                    format!("{} {}", scope.replace(':', " "), s(c, "state"))
                };
                let reason = c["last_failed_call"]["summary"]
                    .as_str()
                    .unwrap_or(s(c, "reason"))
                    .trim()
                    .to_owned();
                (scope.to_owned(), label, reason)
            })
            .collect();
        let reviews = &self.snapshot.status["delivery_reviews"];
        let complete_deliveries: Vec<(String, String)> = self
            .records("deliveries")
            .iter()
            .filter(|d| {
                let body = &d["body"];
                if body["work"] != self.work
                    || !matches!(s(body, "scope"), "complete" | "claimed_complete")
                {
                    return false;
                }
                let href = inbox::handle(d);
                let rev = &reviews[&href];
                rev["decision_count"].as_u64().unwrap_or(0) == 0
                    && rev["accepted"].as_bool().is_none()
            })
            .map(|d| (inbox::handle(d), excerpt(s(&d["body"], "title"), 54)))
            .collect();

        let needs_you_count = requests.len() + paused.len() + complete_deliveries.len();
        let mut open = None;
        let mut resume_scope: Option<String> = None;
        let mut open_delivery: Option<String> = None;
        let mut inbox = false;
        let p = theme::palette(ui);
        let tint = if needs_you_count == 0 {
            p.muted
        } else if !paused.is_empty() {
            p.ink(PEER_CONCERN_COLOR)
        } else {
            p.ink(theme::ACCENT)
        };
        let busy = self.busy;
        ui.menu_button(
            RichText::new(format!("Needs you  {needs_you_count}"))
                .size(13.0_f32)
                .color(tint),
            |ui| {
                if needs_you_count == 0 {
                    ui.weak("Nothing waiting on you in this activity.");
                }
                if !paused.is_empty() {
                    ui.small("Paused scheduling");
                    for (scope, label, reason) in &paused {
                        let tip = if reason.is_empty() {
                            format!("Re-enable scheduling for {scope}")
                        } else {
                            format!("{reason}\nClick to resume scheduling for {scope}")
                        };
                        if ui
                            .add_enabled(!busy, egui::Button::new(format!("Resume · {label}")))
                            .on_hover_text(tip)
                            .clicked()
                        {
                            resume_scope = Some(scope.clone());
                            ui.close();
                        }
                    }
                }
                if !requests.is_empty() {
                    if !paused.is_empty() {
                        ui.separator();
                    }
                    ui.small("Outside steps");
                    for (id, requester, title, action_tip) in &requests {
                        if ui
                            .button(format!("{requester} · {title}"))
                            .on_hover_text(action_tip)
                            .clicked()
                        {
                            open = Some(id.clone());
                            ui.close();
                        }
                    }
                }
                if !complete_deliveries.is_empty() {
                    if !paused.is_empty() || !requests.is_empty() {
                        ui.separator();
                    }
                    ui.small("Complete deliveries awaiting review");
                    for (href, title) in &complete_deliveries {
                        if ui
                            .button(format!("Review · {title}"))
                            .on_hover_text(href)
                            .clicked()
                        {
                            open_delivery = Some(href.clone());
                            ui.close();
                        }
                    }
                }
                ui.separator();
                if ui.button("Open workspace inbox").clicked() {
                    inbox = true;
                    ui.close();
                }
            },
        );
        if let Some(scope) = resume_scope {
            self.command(
                ui.ctx(),
                Command::Control {
                    scope: scope.clone(),
                    state: "running".into(),
                    reason: format!("Operator resumed scheduling for {scope} in Needs you menu"),
                },
            );
        } else if let Some(id) = open {
            self.show_human_request(&id);
        } else if let Some(href) = open_delivery {
            let work = self.work.clone();
            self.open_home_delivery(&href, &work);
        } else if inbox {
            self.inbox.list();
            self.tool = Some(Tool::Inbox);
        }
        let n = self
            .records("deliveries")
            .iter()
            .filter(|r| r["body"]["work"] == self.work)
            .count();
        if ui
            .small_button(format!("Packages  {n}"))
            .on_hover_text("Go to this activity’s delivered work")
            .clicked()
        {
            self.live_board.view = View::Work;
            self.live_board.work_focus = Some(WorkSection::Deliveries);
        }
        let files = self
            .records("work")
            .iter()
            .map(|record| &record["body"])
            .find(|work| work["id"] == self.work)
            .map_or(0, |work| {
                let original = work["materials"].as_array().map_or(0, Vec::len);
                let added: usize = work["amendments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|amendment| amendment["attachments"].as_array())
                    .map(Vec::len)
                    .sum();
                original + added
            });
        if files > 0
            && ui.small_button(format!("Brief files · {files}"))
                .on_hover_text("Open the files supplied with this brief and its amendments")
                .clicked()
        {
            self.live_board.view = View::Work;
            self.live_board.work_focus = Some(WorkSection::BriefFiles);
        }
    }

    fn live_people(&self) -> Vec<String> {
        let mut people: BTreeSet<_> = self
            .records("participation")
            .iter()
            .filter(|r| r["body"]["work"] == self.work)
            .map(|r| s(&r["body"], "persona").to_owned())
            .collect();
        for item in self
            .snapshot
            .active
            .iter()
            .chain(&self.snapshot.active_effects)
            .chain(&self.snapshot.uncertain_calls)
            .filter(|a| a["work"] == self.work)
        {
            people.insert(s(item, "actor").into());
        }
        let mut people: Vec<_> = people.into_iter().collect();
        people.sort_by_cached_key(|id| {
            let active = self.runner_observation.has_worker(&self.work, id);
            (!active, self.label(id).to_lowercase())
        });
        people
    }

    fn live_roster(&mut self, ui: &mut Ui, people: &[String], now: i64) {
        let p = theme::palette(ui);
        let visible_rect = ui.available_rect_before_wrap().intersect(ui.clip_rect());
        let avail_h = visible_rect.height().max(80.0_f32);
        let frame_w = visible_rect.width().max(120.0_f32);
        egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(7)
            .inner_margin(10)
            .show(ui, |ui| {
                let inner_w = (frame_w - 20.0_f32).max(80.0_f32);
                ui.set_width(inner_w);
                ui.set_max_width(inner_w);
                ui.set_max_height((avail_h - 20.0_f32).max(40.0_f32));
                ui.horizontal_wrapped(|ui| {
                    theme::glyph(ui, Icon::People, p.muted);
                    let roster_title = if self.toolchain.is_empty() {
                        "Ensemble"
                    } else {
                        "Ensemble & tools"
                    };
                    ui.add(
                        egui::Label::new(design::semibold(roster_title, 15.0_f32).color(p.text))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    let count_text = if self.toolchain.total_tools > 0 {
                        format!(
                            "{} · {}",
                            people.len(),
                            counted(self.toolchain.total_tools as u64, "tool", "tools"),
                        )
                    } else {
                        people.len().to_string()
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(count_text)
                                .size(12.0_f32)
                                .color(p.muted),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                });
                ui.add_space(4.0_f32);
                let scroll_rect = ui.available_rect_before_wrap().intersect(ui.clip_rect());
                let scroll_h = scroll_rect.height().max(40.0_f32);
                let scroll_w = scroll_rect.width().max(80.0_f32);
                ui.scope(|ui| {
                    ui.visuals_mut().clip_rect_margin = 0.0_f32;
                    ui.set_clip_rect(scroll_rect);
                    egui::ScrollArea::vertical()
                        .id_salt(("live-roster", &self.work))
                        .max_width(scroll_w)
                        .max_height(scroll_h)
                        .min_scrolled_height(0.0_f32)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let content_w = ui
                                .available_width()
                                .min((scroll_w - 8.0_f32).max(80.0_f32))
                                .max(80.0_f32);
                            ui.set_width(content_w);
                            ui.set_max_width(content_w);
                            if !self.toolchain.is_empty() {
                                widgets::toolchain_strip(ui, &self.toolchain, "live", 10, true);
                                ui.add_space(5.0_f32);
                            }
                            if people.is_empty() {
                                ui.weak("No participants in this activity.");
                            }
                            for person in people {
                                ui.push_id(person, |ui| {
                                    let working =
                                        self.runner_observation.has_worker(&self.work, person);
                                    let paused = self.records("controls").iter().any(|c| {
                                        c["state"] != "running"
                                            && s(c, "scope").strip_prefix("persona:")
                                                == Some(person.as_str())
                                    });
                                    let hue = self.color(person);
                                    let is_filtered = self.live_board.person == *person;
                                    let stripe = if working {
                                        p.ink(TEAL)
                                    } else if paused {
                                        p.ink(PEER_CONCERN_COLOR)
                                    } else {
                                        p.ink(hue)
                                    };
                                    let card_border = if is_filtered {
                                        p.border_for(hue)
                                    } else {
                                        p.border
                                    };
                                    let inner = egui::Frame::new()
                                        .fill(p.field)
                                        .stroke(Stroke::new(1.0_f32, card_border))
                                        .corner_radius(6)
                                        .inner_margin(egui::Margin {
                                            left: 10,
                                            right: 8,
                                            top: 5,
                                            bottom: 5,
                                        })
                                        .show(ui, |ui| {
                                            let card_w = ui
                                                .available_width()
                                                .min((ui.clip_rect().right() - ui.cursor().left()).max(60.0_f32))
                                                .max(60.0_f32);
                                            ui.set_width(card_w);
                                            ui.set_max_width(card_w);
                                            self.live_person(ui, person, now);
                                        });
                                    let rect = inner.response.rect.shrink(1.0_f32);
                                    ui.painter().line_segment(
                                        [
                                            rect.left_top() + egui::vec2(1.25_f32, 5.0_f32),
                                            rect.left_bottom() + egui::vec2(1.25_f32, -5.0_f32),
                                        ],
                                        Stroke::new(2.5_f32, stripe),
                                    );
                                    ui.add_space(4.0_f32);
                                });
                            }
                            ui.add_space(10.0_f32);
                        });
                });
            });
    }

    fn live_person(&mut self, ui: &mut Ui, person: &str, now: i64) {
        let p = theme::palette(ui);
        let name = self.label(person).to_owned();
        let hue = self.color(person);
        let color = p.ink(hue);
        let open_activity = self
            .records("work")
            .iter()
            .any(|r| r["body"]["id"] == self.work && r["body"]["phase"] == "open");
        let part_rec = self
            .records("participation")
            .iter()
            .find(|r| r["body"]["work"] == self.work && r["body"]["persona"] == person)
            .cloned();
        let can_message = part_rec.as_ref().is_some_and(|r| {
            let b = &r["body"];
            b["declined"] != true
                && !b["departure"].is_string()
                && !b["departure"].is_object()
                && !b["closed_by_activity"].is_string()
        });
        let is_paused = self.records("controls").iter().any(|c| {
            c["state"] != "running" && s(c, "scope").strip_prefix("persona:") == Some(person)
        });
        let worker = self.runner_observation.has_worker(&self.work, person);
        let has_active_call = self
            .snapshot
            .active
            .iter()
            .any(|c| c["work"] == self.work && c["actor"] == person);
        let has_active_effect = self
            .snapshot
            .active_effects
            .iter()
            .any(|e| e["work"] == self.work && e["actor"] == person);
        let stage_person = self
            .stage
            .model
            .persona_in_work(person, &self.work)
            .or_else(|| self.stage.model.persona(person))
            .cloned();
        let has_active_workcell = stage_person
            .as_ref()
            .is_some_and(|sp| sp.active_workcell.is_some());
        let is_live = worker || has_active_call || has_active_effect || has_active_workcell;
        let filtered = self.live_board.person == person;
        let epoch = self
            .records("personas")
            .iter()
            .find(|r| s(&r["body"], "id") == person)
            .and_then(|r| r["body"]["epoch"].as_u64())
            .filter(|&e| e > 0);
        let (live_eval, base_eval, basis_code, basis_label) =
            widgets::persona_live_eval(self, person, Some(&self.work));
        let rev_state = part_rec
            .as_ref()
            .and_then(|r| dialogs::RecipientState::read(r, open_activity));
        let cont_kind = part_rec
            .as_ref()
            .map(|r| s(&r["body"]["continuation"], "kind"))
            .unwrap_or("");
        let is_waiting = open_activity
            && part_rec
                .as_ref()
                .is_some_and(|r| work_status::current_wait(&r["body"]));

        let (status_lbl, status_col) = if is_live {
            ("● Live", TEAL)
        } else if is_paused {
            ("⏸ Paused", PEER_CONCERN_COLOR)
        } else if is_waiting || matches!(cont_kind, "wait" | "waiting") {
            ("◔ Waiting", theme::ACCENT)
        } else if cont_kind == "stop" {
            ("○ Stopped", p.muted)
        } else {
            ("· Ready", p.muted)
        };
        let state_detail = self.persona_state(person);

        let mut open_profile = false;
        let mut toggle_filter = false;
        let mut open_lab = false;
        let mut enable_paused = false;
        let mut review_choice = None;
        let mut message_clicked = false;
        let can_review = self.dialog.is_none() && !self.busy;

        // Row 1 (~24px): sigil + Name + semantic status pill + [E1] + Message icon button
        egui::Sides::new()
            .shrink_left()
            .height(24.0_f32)
            .spacing(4.0_f32)
            .show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    let (sig_rect, sig_resp) =
                        ui.allocate_exact_size(egui::Vec2::splat(22.0_f32), egui::Sense::click());
                    self.paint_persona_sigil(ui, sig_rect, person, Some(self.work.as_str()));
                    if sig_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(format!("Open {name} profile"))
                        .clicked()
                    {
                        open_profile = true;
                    }
                    let name_resp = ui
                        .add(
                            egui::Label::new(
                                design::semibold(&name, 13.0_f32)
                                    .color(if filtered { color } else { p.text }),
                            )
                            .truncate()
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(if filtered {
                            format!("{name} · filtered in live stream · click to show everyone")
                        } else {
                            format!("{name} · click to filter live stream")
                        });
                    if name_resp.clicked() {
                        toggle_filter = true;
                    }
                    // Compact semantic status pill (○ Stopped / ◔ Waiting / ● Live)
                    let st_fill = p.wash(status_col);
                    let st_ink = p.ink_on(status_col, st_fill);
                    egui::Frame::new()
                        .fill(st_fill)
                        .stroke(Stroke::new(0.7_f32, p.border_for(status_col)))
                        .corner_radius(4)
                        .inner_margin(egui::Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.label(RichText::new(status_lbl).size(10.0_f32).color(st_ink));
                        })
                        .response
                        .on_hover_text(&state_detail);
                    if let Some(ep) = epoch {
                        epoch_badge(ui, ep, color);
                    }
                },
                |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0_f32;
                    if can_message
                        && theme::icon_button(ui, Icon::Conversation, &format!("Message {name}"))
                            .clicked()
                    {
                        message_clicked = true;
                    }
                },
            );

        // Compact primary model + ACP delegated workcell chip row (when available from StageModel)
        if let Some(ref sp) = stage_person {
            let raw_model = sp
                .active_call_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| (!sp.model.trim().is_empty()).then_some(sp.model.trim()));
            let roster_wc = sp
                .active_workcell
                .as_ref()
                .or(sp.recent_workcell.as_ref());
            if raw_model.is_some() || roster_wc.is_some() {
                ui.add_space(2.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 2.5_f32);
                    if let Some(m) = raw_model {
                        let short = design::short_model_badge(m);
                        let lbl = if short.trim().is_empty() { m } else { short.as_str() };
                        let tip = if !sp.provider_route.trim().is_empty() {
                            format!("{} · {m}", sp.provider_route.trim())
                        } else {
                            m.to_owned()
                        };
                        compact_pill(ui, lbl, p.muted, true, &tip);
                    }
                    if let Some(wc) = roster_wc {
                        let wc_tone = if wc.is_active { TEAL } else { p.muted };
                        let tip = workcell_tooltip_live(wc);
                        compact_pill(ui, &wc.badge_label(), wc_tone, false, &tip);
                    }
                });
            }
        }

        // Row 2 (~20px): compact 2-drive micro-bar on left + right-aligned Resume… / Wake… / Enable (zero orphan wrap!)
        ui.add_space(2.0_f32);
        egui::Sides::new()
            .shrink_left()
            .height(20.0_f32)
            .spacing(4.0_f32)
            .show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    if let Some(ev) = live_eval {
                        let top2 = widgets::top_drives(ev, 2);
                        let is_ctx = basis_code == "contextual";
                        let basis_col = if is_ctx { TEAL } else { p.muted };
                        let tip_lines = widgets::top_drives(ev, 3)
                            .into_iter()
                            .map(|(k, v)| {
                                let delta = if is_ctx {
                                    base_eval
                                        .and_then(|b| b.outputs.get(&k))
                                        .map(|b| v - b.value)
                                        .filter(|d| d.abs() >= 0.08_f64)
                                } else {
                                    None
                                };
                                match delta {
                                    Some(d) => format!("{} {:+.2} ({:+.2})", title(&k), v, d),
                                    None => format!("{} {:+.2}", title(&k), v),
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        let basis_tag = if is_ctx { "Live weather" } else { basis_label };
                        let strip_resp = ui
                            .horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                // Tiny basis dot (teal = live weather, muted = baseline)
                                let (dr, _) = ui.allocate_exact_size(
                                    egui::vec2(6.0_f32, 12.0_f32),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(dr.center(), 2.3_f32, p.ink(basis_col));
                                for (k, v) in &top2 {
                                    let short_k = short_drive_label(k);
                                    let bar_frac = (v.abs() as f32).clamp(0.1_f32, 1.0_f32);
                                    let bar_col = if *v >= 0.0 {
                                        p.ink(TEAL)
                                    } else {
                                        p.ink(PURPLE)
                                    };
                                    ui.label(
                                        RichText::new(short_k)
                                            .size(10.0_f32)
                                            .color(p.muted),
                                    );
                                    let (br, _) = ui.allocate_exact_size(
                                        egui::vec2(20.0_f32, 8.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    let track = egui::Rect::from_center_size(
                                        br.center(),
                                        egui::vec2(br.width(), 3.5_f32),
                                    );
                                    let track_col = if p.dark {
                                        p.hairline
                                    } else {
                                        p.border.lerp_to_gamma(p.muted, 0.55_f32)
                                    };
                                    ui.painter().rect_filled(track, 1.5_f32, track_col);
                                    let fill_r = egui::Rect::from_min_size(
                                        track.min,
                                        egui::vec2(track.width() * bar_frac, track.height()),
                                    );
                                    ui.painter().rect_filled(fill_r, 1.5_f32, bar_col);
                                }
                            })
                            .response
                            .interact(egui::Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "{basis_tag}\n{tip_lines}\nClick to inspect in Character Lab"
                            ));
                        if strip_resp.clicked() {
                            open_lab = true;
                        }
                    } else if epoch.is_some()
                        && ui
                            .link(RichText::new("Mind →").size(10.5_f32))
                            .on_hover_text("Inspect character network in Character Lab")
                            .clicked()
                    {
                        open_lab = true;
                    }
                },
                |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                    if is_paused {
                        if ui
                            .add_enabled(
                                !self.busy,
                                egui::Button::new(
                                    RichText::new("Enable")
                                        .size(10.5_f32)
                                        .color(p.ink(PEER_CONCERN_COLOR)),
                                )
                                .small(),
                            )
                            .on_hover_text(format!("Re-enable scheduling for {name}"))
                            .clicked()
                        {
                            enable_paused = true;
                        }
                    } else if let Some(dialogs::RecipientState::Review(choice)) = rev_state {
                        let lbl = if cont_kind == "wait" {
                            "Wake…"
                        } else {
                            "Resume…"
                        };
                        if ui
                            .add_enabled(
                                can_review,
                                egui::Button::new(
                                    RichText::new(lbl)
                                        .size(10.5_f32)
                                        .color(p.ink(theme::ACCENT)),
                                )
                                .small(),
                            )
                            .on_hover_text(format!(
                                "Review {name}'s chosen continuation and wake/resume"
                            ))
                            .clicked()
                        {
                            review_choice = Some(choice);
                        }
                    }
                },
            );

        if open_profile {
            self.show_person(person);
        }
        if message_clicked {
            self.address_in_live(person);
        }
        if toggle_filter {
            if filtered {
                self.live_board.person.clear();
            } else {
                self.live_board.person = person.to_owned();
                self.live_board.pane = Pane::Timeline;
            }
            self.live_board.reset_filter();
        }
        if open_lab {
            self.persona = person.to_owned();
            self.tool = Some(Tool::Character);
        }
        if enable_paused {
            self.command(
                ui.ctx(),
                Command::Control {
                    scope: format!("persona:{person}"),
                    state: "running".into(),
                    reason: format!("Operator enabled persona:{person} in Live Command Room"),
                },
            );
        }
        if let Some(choice) = review_choice {
            self.review_continuation(choice);
        }
        let calls = self
            .snapshot
            .active
            .iter()
            .filter(|c| c["work"] == self.work && c["actor"] == person);
        let effects = self
            .snapshot
            .active_effects
            .iter()
            .filter(|e| e["work"] == self.work && e["actor"] == person);
        let mut occupied = false;
        let mut open = None;
        let worker = self.runner_observation.has_worker(&self.work, person);
        for call in calls {
            occupied = true;
            let color = if worker { p.ink(TEAL) } else { p.muted };
            let bps = if worker {
                self.live_call_bps(person, s(call, "id"))
            } else {
                0.0_f32
            };
            ui.horizontal_wrapped(|ui| {
                live_dot(ui, color, worker);
                ui.label(
                    design::semibold(call_stage(call, now, worker), 13.0_f32).color(color),
                );
                if bps > 0.0_f32 {
                    theme::badge(ui, &format_stream_rate(bps.max(1.0_f32)), TEAL);
                }
                if let Some(at) = call["created"].as_i64() {
                    ui.label(
                        RichText::new(age(now.saturating_sub(at)))
                            .size(12.0_f32)
                            .color(p.muted),
                    )
                    .on_hover_text(format!("Prepared at {}", time_label(at)));
                }
            });
            prepared_selection(ui, call);
            if let (Some(bytes), Some(at)) =
                (call["stream_bytes"].as_u64(), call["observed_at"].as_i64())
            {
                let elapsed = now.saturating_sub(at);
                let when = if elapsed <= 0 {
                    "just now".into()
                } else {
                    format!("{} ago", age(elapsed))
                };
                let rate_prefix = if bps > 0.0_f32 {
                    format!("{} · ", format_stream_rate(bps.max(1.0_f32)))
                } else {
                    String::new()
                };
                small_text(
                    ui,
                    format!(
                        "{rate_prefix}{} received · last observed {when}",
                        desktop_fmt::format_bytes(bytes)
                    ),
                );
                if worker {
                    if let Some(samples) = self.live_board.traces.get(s(call, "id")) {
                        draw_trace(ui, samples, p.ink(TEAL));
                    }
                }
            } else if matches!(s(call, "state"), "dispatched" | "probe_dispatched") {
                small_text(ui, "No response bytes observed");
            }
        }
        for call in self.snapshot.uncertain_calls.iter()
            .filter(|c| c["work"] == self.work && c["actor"] == person) {
            occupied = true;
            ui.label(RichText::new(call_stage(call, now, false)).small().color(p.ink(theme::ACCENT)))
                .on_hover_text(s(call, "id"));
        }
        for effect in effects {
            occupied = true;
            let state = effect_stage(effect, worker);
            let live_effect = s(effect, "state") == "dispatched" && worker;
            let color = match s(effect, "state") {
                "dispatched" if worker => p.ink(TEAL),
                "uncertain" => p.ink(theme::ACCENT),
                _ => p.muted,
            };
            ui.horizontal_wrapped(|ui| {
                live_dot(ui, color, live_effect);
                ui.label(design::semibold(state, 13.0_f32).color(color));
            });
            let eff_tool = s(effect, "tool");
            let eff_label = tool_result::operation_name(eff_tool);
            let reference = effect["job"].as_str().or(effect["operation"].as_str());
            if let Some(reference) = reference {
                if ui
                    .link(RichText::new(eff_label).size(13.0_f32))
                    .on_hover_text(format!(
                        "Inspect the retained job or tool request ({eff_tool})"
                    ))
                    .clicked()
                {
                    open = Some(reference.to_owned());
                }
            } else {
                small_text(ui, eff_label);
            }
            if let Some(reference) = foreground_details(ui, effect, now) {
                open = Some(reference);
            }
            if let Some(start) = effect["started"].as_i64() {
                small_text(
                    ui,
                    format!("Started {} ago", age(now.saturating_sub(start))),
                );
            }
            if !effect["cancellation"].is_null() {
                small_text(ui, "Cancellation requested");
            }
        }
        if worker && !occupied {
            occupied = true;
            theme::badge(ui, "Admitted by runner", TEAL);
        }
        if let Some(reference) = open {
            self.open_resource(ui.ctx(), reference);
        }
        if !occupied {
            let part = part_rec
                .as_ref()
                .map(|r| &r["body"])
                .unwrap_or(&Value::Null);
            let continuation = &part["continuation"];
            let reason = continuation["reason"]
                .as_str()
                .or(continuation["purpose"].as_str())
                .unwrap_or("");
            let still_here = part["accepted"] == true
                && part["departure"].is_null()
                && part["closed_by_activity"].is_null();
            let open = still_here && open_activity;
            // Row 3 (compact single-line stance/reason + hover for full markdown & latest decision)
            let last_dec = self
                .live_board
                .stance_whispers
                .latest_decision_by_actor
                .get(person)
                .and_then(|&idx| self.character_decisions.get(idx));
            let last_inv = last_dec.map(|d| s(d, "invocation").to_owned());
            let last_stamp = last_dec.map(|d| s(d, "accepted_utc").to_owned());
            if open && !reason.trim().is_empty() {
                let preview = excerpt(reason, 84);
                let resp = ui.add(
                    egui::Label::new(RichText::new(preview).size(11.5_f32).color(p.muted))
                        .truncate()
                        .sense(if last_inv.is_some() {
                            egui::Sense::click()
                        } else {
                            egui::Sense::hover()
                        }),
                );
                let resp = resp.on_hover_ui(|ui| {
                    ui.set_max_width(ui.spacing().tooltip_width);
                    document::message_markdown(ui, reason);
                    if let Some(ref st) = last_stamp {
                        if !st.is_empty() {
                            ui.add_space(4.0_f32);
                            ui.weak(format!("Latest decision · {st} (click to inspect)"));
                        }
                    }
                });
                if let Some(ref inv) = last_inv {
                    if !inv.is_empty()
                        && resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        self.open_resource(ui.ctx(), format!("experience:{inv}@1"));
                    }
                }
            } else if let Some(ref inv) = last_inv {
                if !inv.is_empty() {
                    let stamp = last_stamp.as_deref().unwrap_or("");
                    let short_t = stamp.get(..16).unwrap_or(stamp);
                    let label = if short_t.is_empty() {
                        "Latest decision".to_owned()
                    } else {
                        format!("Latest decision · {short_t}")
                    };
                    if text_action(ui, &label).on_hover_text(stamp).clicked() {
                        self.open_resource(ui.ctx(), format!("experience:{inv}@1"));
                    }
                }
            }
            if open && matches!(s(continuation, "kind"), "wait" | "waiting") {
                let mut steps = Vec::new();
                for v in continuation["on_events"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let Some((id, revision)) = v
                        .strip_prefix("human_request:")
                        .and_then(|h| h.rsplit_once('@'))
                    else {
                        continue;
                    };
                    let Some(request) = self
                        .records("human_requests")
                        .iter()
                        .find(|r| r["reference"]["id"] == id && r["body"]["work"] == self.work)
                    else {
                        continue;
                    };
                    let req_title = s(&request["body"], "title");
                    let detail = if request["body"]["requester"] == person {
                        format!(
                            "Waiting for a human update on {req_title} (edition {revision})."
                        )
                    } else {
                        format!("Following {req_title} (edition {revision}).")
                    };
                    steps.push((id.to_owned(), req_title.to_owned(), detail));
                }
                for (id, req_title, detail) in steps {
                    let label = format!("↗ {}", excerpt(&req_title, 42));
                    if text_action(ui, &label)
                        .on_hover_text(format!("{detail}\nOpen in Needs you."))
                        .clicked()
                    {
                        self.show_human_request(&id);
                    }
                }
            }
        }
        self.last_tool_result(ui, person, now);
    }

    fn live_call_bps(&self, actor: &str, call_id: &str) -> f32 {
        if let Some(tr) = self.stage.stream.trace(actor) {
            if tr.bytes_per_sec > 0.0_f32 && tr.bytes_per_sec.is_finite() {
                return tr.bytes_per_sec;
            }
        }
        if let Some(samples) = self.live_board.traces.get(call_id) {
            if samples.len() >= 2 {
                let last = samples.back().copied();
                let prev = samples
                    .iter()
                    .rev()
                    .skip(1)
                    .find(|(t, _)| last.is_some_and(|(lt, _)| lt > *t))
                    .copied();
                if let (Some((t0, b0)), Some((t1, b1))) = (prev, last) {
                    let dt = (t1 - t0) as f32;
                    if dt > 0.0_f32 && b1 > b0 {
                        return (b1 - b0) as f32 / dt;
                    }
                }
            }
        }
        0.0_f32
    }
}

fn draw_trace(ui: &mut Ui, samples: &VecDeque<(i64, u64)>, color: Color32) {
    let (Some(&(first_time, first_bytes)), Some(&(last_time, last_bytes))) =
        (samples.front(), samples.back())
    else {
        return;
    };
    if last_time <= first_time || last_bytes <= first_bytes {
        return;
    }
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 23.0_f32),
        egui::Sense::hover(),
    );
    let p = theme::palette(ui);
    let area = rect.shrink2(egui::vec2(2.0_f32, 3.0_f32));
    let painter = ui.painter();
    painter.hline(
        area.x_range(),
        area.bottom(),
        Stroke::new(
            1.0_f32,
            if p.dark {
                p.hover
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            },
        ),
    );
    let points = samples
        .iter()
        .map(|(time, bytes)| {
            let x = (*time - first_time) as f32 / (last_time - first_time) as f32;
            let y = (*bytes - first_bytes) as f32 / (last_bytes - first_bytes) as f32;
            egui::pos2(
                area.left() + x * area.width(),
                area.bottom() - y * area.height(),
            )
        })
        .collect();
    painter.add(egui::Shape::line(points, Stroke::new(1.6_f32, color)));
    painter.circle_filled(area.right_top(), 2.0_f32, color);
    let avg_bps = (last_bytes - first_bytes) as f32 / (last_time - first_time) as f32;
    response.on_hover_text(format!(
        "Observed response-stream bytes · {} to {} B in {} ({})",
        desktop_fmt::format_count(first_bytes),
        desktop_fmt::format_count(last_bytes),
        age(last_time - first_time),
        format_stream_rate(avg_bps.max(1.0_f32)),
    ));
}

enum EventAction {
    CommandReceipt(String),
    Agreement(String),
    Open(String),
    Package(String),
    Finding { event: i64, digest: String },
    SourceFile {
        source: String,
        object: String,
        name: String,
    },
    Profile(String),
    Address(String),
    Reply(String, String, String),
    Request(String),
    PacketChanges { event: i64, edition: String, work: String },
    Receipt(i64),
    Rejection(i64),
    Expand(Option<i64>),
}

impl App {
    fn sync_search_labels(&mut self) {
        if self.live_board.search.trim().is_empty() {
            return;
        }
        if self.live_board.labels_generation == self.home_index.generation {
            return;
        }
        self.live_board.person_labels.clear();
        self.live_board.labels_generation = self.home_index.generation;
        let Some(personas) = self.snapshot.status["personas"].as_array() else {
            return;
        };
        for r in personas {
            let id = s(&r["body"], "id");
            let label = s(&r["body"], "label");
            if !id.is_empty() && !label.is_empty() {
                self.live_board
                    .person_labels
                    .insert(id.to_owned(), label.to_lowercase());
            }
        }
    }

    fn live_timeline(&mut self, ui: &mut Ui, _wide: bool) {
        let p = theme::palette(ui);
        let avail_h = ui.available_height().max(80.0_f32);
        self.sync_search_labels();
        self.live_board.index(&self.events);
        let broadcast_count = self.live_board.broadcast_count;
        let message_count = self.live_board.message_count;
        let file_count = self.live_board.file_count;
        let problem_count = self.live_board.problem_count;
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(7)
            .inner_margin(10)
            .show(ui, |ui| {
                let tl_w = ui
                    .available_width()
                    .min(ui.clip_rect().width())
                    .max(120.0_f32);
                ui.set_min_width(tl_w);
                ui.set_max_width(tl_w);
                ui.set_max_height((avail_h - 20.0_f32).max(40.0_f32));
                let before = (self.live_board.filter, self.live_board.search.clone());
                let option_label = |filter: Filter| -> String {
                    match filter {
                        Filter::Broadcasts if broadcast_count > 0 => {
                            format!("Broadcasts · {broadcast_count}")
                        }
                        Filter::Messages if message_count > 0 => {
                            format!("Messages · {message_count}")
                        }
                        Filter::Files if file_count > 0 => format!("Files · {file_count}"),
                        Filter::Problems if problem_count > 0 => {
                            format!("Problems · {problem_count}")
                        }
                        other => other.label().to_owned(),
                    }
                };
                let end = ui
                    .horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                        let selected_label = option_label(self.live_board.filter);
                        egui::ComboBox::from_id_salt("live-event-type")
                            .width(142.0_f32)
                            .truncate()
                            .selected_text(selected_label)
                            .show_ui(ui, |ui| {
                                for (filter, _) in Filter::OPTIONS {
                                    if filter == Filter::Broadcasts
                                        && broadcast_count == 0
                                        && self.live_board.filter != Filter::Broadcasts
                                    {
                                        continue;
                                    }
                                    let text = option_label(filter);
                                    let rich = if filter == Filter::Problems && problem_count > 0 {
                                        RichText::new(text).color(p.ink(PEER_CONCERN_COLOR))
                                    } else {
                                        RichText::new(text)
                                    };
                                    ui.selectable_value(&mut self.live_board.filter, filter, rich);
                                }
                            });
                        let has_focus = !self.live_board.person.is_empty();
                        let reserve = (if self.live_board.hold.is_some() { 260.0_f32 } else { 180.0_f32 })
                            + if has_focus { 140.0_f32 } else { 0.0_f32 };
                        let max_search = ui.available_width().max(110.0_f32);
                        let search_w = (ui.available_width() - reserve)
                            .clamp(115.0_f32, 220.0_f32)
                            .min(max_search);
                        ui.allocate_ui_with_layout(
                            egui::vec2(search_w, ui.spacing().interact_size.y),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_width(search_w);
                                design::search_field(
                                    ui,
                                    &mut self.live_board.search,
                                    "Search timeline…",
                                    ("live-timeline-search", &self.work),
                                );
                            },
                        );
                        if before.0 != self.live_board.filter || before.1 != self.live_board.search
                        {
                            self.sync_search_labels();
                            self.live_board.reset_filter();
                        }
                        small_text(
                            ui,
                            counted(self.live_board.matches.len() as u64, "event", "events"),
                        );
                        if let Some(hold) = self.live_board.hold {
                            compact_pill(
                                ui,
                                &format!("Pinned #{}", hold.at),
                                theme::ACCENT,
                                true,
                                "Timeline held at this event from scrub-bar or scroll",
                            );
                        }
                        if has_focus {
                            let focus_name = self.label(&self.live_board.person).to_owned();
                            let focus_col = self.color(&self.live_board.person);
                            compact_pill(
                                ui,
                                &format!("Focus · {focus_name}"),
                                focus_col,
                                false,
                                "Filtered to one persona",
                            );
                            if ui
                                .small_button("× Clear")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Show all personas in live stream")
                                .clicked()
                            {
                                self.live_board.person.clear();
                                self.live_board.reset_filter();
                            }
                        }
                        self.live_board.follow_control(ui, &self.events, self.cursor)
                    })
                    .inner;
                ui.separator();
                self.current_reply_area(ui);
                let start = end.saturating_sub(self.live_board.limit);
                let scroll_rect = ui.available_rect_before_wrap().intersect(ui.clip_rect());
                let scroll_h = scroll_rect.height().max(40.0_f32);
                let scroll_w = scroll_rect.width().max(80.0_f32);
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt(("live-event-rows", &self.work))
                    .max_width(scroll_w)
                    .max_height(scroll_h)
                    .min_scrolled_height(0.0_f32)
                    .auto_shrink([false, false]);
                if std::mem::take(&mut self.live_board.jump_to_latest) {
                    scroll = scroll.vertical_scroll_offset(0.0_f32);
                }
                let mut action = None;
                let result = scroll.show(ui, |ui| {
                    let rows_w = ui
                        .available_width()
                        .min((scroll_w - 8.0_f32).max(80.0_f32))
                        .max(80.0_f32);
                    ui.set_width(rows_w);
                    ui.set_max_width(rows_w);
                    if end == 0 {
                        let pal = theme::palette(ui);
                        ui.add_space(14.0_f32);
                        if let Some(hold) = self.live_board.hold.filter(|_| !self.live_board.matches.is_empty()) {
                            ui.label(
                                design::semibold(
                                    format!("No matching events through #{}", hold.at),
                                    theme::BODY_TEXT,
                                )
                                .color(pal.text),
                            );
                            ui.weak("Use Next event to read the first later match, or Return to latest to follow the feed.");
                            return;
                        }
                        ui.label(
                            design::semibold("No events in this view", theme::BODY_TEXT)
                                .color(pal.text),
                        );
                        if self.live_board.filter == Filter::All
                            && self.live_board.person.is_empty()
                            && self.live_board.search.trim().is_empty()
                        {
                            ui.weak("Activity will appear here when the runtime records an event.");
                        } else if ui.link("Show all events").clicked() {
                            self.live_board.filter = Filter::All;
                            self.live_board.person.clear();
                            self.live_board.search.clear();
                            self.live_board.reset_filter();
                        }
                        return;
                    }
                    let mut previous_date = None;
                    for i in self.live_board.matches[start..end].iter().rev() {
                        let event = &self.events[*i];
                        let date = s(event, "created_utc").get(..10).unwrap_or("");
                        if !date.is_empty() && previous_date != Some(date) {
                            ui.add_space(6.0_f32);
                            ui.label(
                                RichText::new(format!("{date}   UTC"))
                                    .monospace()
                                    .size(10.5_f32)
                                    .extra_letter_spacing(1.0_f32)
                                    .color(theme::palette(ui).muted),
                            );
                            ui.add_space(3.0_f32);
                            previous_date = Some(date);
                        }
                        ui.push_id(event["event"].as_i64(), |ui| {
                            if let Some(selected) = self.timeline_event(ui, event) {
                                action = Some(selected);
                            }
                        });
                        ui.add_space(7.0_f32);
                    }
                    if start > 0
                        && ui
                            .button(format!("Show {} earlier", PAGE.min(start)))
                            .clicked()
                    {
                        self.live_board.limit = self.live_board.limit.saturating_add(PAGE);
                    }
                    ui.add_space(16.0_f32);
                });
                if self.live_board.hold.is_none() && result.state.offset.y > 32.0_f32 {
                    self.live_board.hold = Some(Hold::new(self.cursor, self.cursor));
                }
                match action {
                    Some(EventAction::CommandReceipt(reference)) => {
                        let cmd = self.command_bench.locate(reference);
                        self.command(ui.ctx(),cmd);
                    }
                    Some(EventAction::Open(reference)) => self.open_resource(ui.ctx(), reference),
                    Some(EventAction::Agreement(reference)) => self.show_agreements(Some(reference)),
                    Some(EventAction::Package(reference)) => self.open_issued_package(ui.ctx(), &reference),
                    Some(EventAction::Finding { event, digest }) => self.open_finding_notice(ui.ctx(), event, &digest),
                    Some(EventAction::SourceFile { source, object, name }) => {
                        self.open_named_resource(ui.ctx(), object, Some((source, name)))
                    }
                    Some(EventAction::Profile(person)) => self.show_person(&person),
                    Some(EventAction::Address(person)) => self.address_in_live(&person),
                    Some(EventAction::Reply(person, reference, quote)) => {
                        self.reply_in_live(&person, &reference, &quote)
                    }
                    Some(EventAction::Request(id)) => self.show_human_request(&id),
                    Some(EventAction::PacketChanges { event, edition, work }) => self.open_packet_changes(ui.ctx(), event, &edition, &work),
                    Some(EventAction::Receipt(seq)) => self.open_message_receipt(ui.ctx(), seq),
                    Some(EventAction::Rejection(seq)) => self.open_rejection(ui.ctx(), seq),
                    Some(EventAction::Expand(seq)) => {
                        if seq.is_some() {
                            self.live_board.hold.get_or_insert(Hold::new(self.cursor, self.cursor));
                        }
                        self.live_board.expanded = seq;
                    }
                    None => {}
                }
            });
    }

    pub(super) fn feedback_title<'a>(&'a self, event: &'a Value, reference: &str) -> &'a str {
        if let Some(title) = event["body"]["delivery_title"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        {
            return title;
        }
        let issue = self.home_index.delivery_issue(reference).and_then(|seq| {
            self.events
                .binary_search_by_key(&seq, |row| row["event"].as_i64().unwrap_or(0))
                .ok()
        });
        if let Some(title) = issue
            .and_then(|i| self.events[i]["body"]["title"].as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return title;
        }
        self.records("deliveries")
            .iter()
            .find(|d| inbox::handle(d) == reference)
            .map_or("", |d| s(&d["body"], "title"))
    }

    fn timeline_event(&self, ui: &mut Ui, event: &Value) -> Option<EventAction> {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let seq = event["event"].as_i64().unwrap_or(0);
        let kind = s(event, "kind");
        let body = &event["body"];
        let result = &event["tool_outcome"];
        let actor = s(event, "actor");
        let runtime = actor == "runtime" && operator_desk::author(event).is_none();
        let persona = event["invocation"].is_string() && !runtime;
        let who = self.event_author(event);
        let tint = if persona {
            p.ink(self.color(actor))
        } else if runtime {
            p.muted
        } else {
            p.accent
        };
        let broadcast = is_broadcast_message(event);
        let problem = is_problem_event(event);
        let voice = TurnVoice::classify(event);
        let accent = timeline_accent(event, p);
        let challenge_base = match kind {
            "decision_rejected" | "dissent" => PEER_CONCERN_COLOR,
            "package_review" if s(body, "verdict") == "concern" => PEER_CONCERN_COLOR,
            _ => theme::ACCENT,
        };
        let challenge_ink = p.ink(challenge_base);
        let folio_ink = p.ink(PURPLE);
        let dialogue_rail_ink = if broadcast { p.ink(TEAL) } else { tint };
        let heading = if broadcast {
            if feedback_reference(event).is_some() {
                "left package feedback".into()
            } else if kind == "user_message" && s(body, "text").trim().is_empty() {
                let files = human_file_count(event);
                if files > 0 {
                    format!("sent {}", counted(files as u64, "file", "files"))
                } else {
                    String::new()
                }
            } else if matches!(kind, "reply" | "request_reply") {
                "replied".into()
            } else {
                String::new()
            }
        } else {
            self.event_heading(event)
        };
        let frame = match voice {
            TurnVoice::Dialogue => {
                let fill = if broadcast {
                    p.panel.lerp_to_gamma(TEAL, if dark { 0.045_f32 } else { 0.03_f32 })
                } else if !persona && !runtime {
                    p.panel
                        .lerp_to_gamma(theme::ACCENT, if dark { 0.045_f32 } else { 0.03_f32 })
                } else {
                    p.panel
                };
                let border = if broadcast {
                    p.ink(TEAL).gamma_multiply(0.32_f32)
                } else if !persona && !runtime {
                    p.ink(theme::ACCENT).gamma_multiply(0.30_f32)
                } else {
                    p.border
                };
                egui::Frame::new()
                    .fill(fill)
                    .stroke(Stroke::new(1.0_f32, border))
                    .corner_radius(7)
                    .inner_margin(egui::Margin {
                        left: 15,
                        right: 11,
                        top: 8,
                        bottom: 8,
                    })
            }
            TurnVoice::ToolAction => {
                let base = if dark {
                    p.field.lerp_to_gamma(p.panel, 0.5_f32)
                } else {
                    p.header
                };
                let fill = if problem {
                    base.lerp_to_gamma(PEER_CONCERN_COLOR, 0.05_f32)
                } else {
                    base
                };
                let border = if problem {
                    p.ink(PEER_CONCERN_COLOR).gamma_multiply(0.45_f32)
                } else {
                    p.border
                };
                egui::Frame::new()
                    .outer_margin(egui::Margin {
                        left: 12,
                        right: 0,
                        top: 0,
                        bottom: 0,
                    })
                    .fill(fill)
                    .stroke(Stroke::new(1.0_f32, border))
                    .corner_radius(5)
                    .inner_margin(egui::Margin {
                        left: if problem { 12 } else { 10 },
                        right: 9,
                        top: 6,
                        bottom: 6,
                    })
            }
            TurnVoice::Challenge => egui::Frame::new()
                .fill(p.panel.lerp_to_gamma(
                    challenge_base,
                    if dark { 0.09_f32 } else { 0.055_f32 },
                ))
                .stroke(Stroke::new(
                    1.0_f32,
                    challenge_ink.gamma_multiply(if dark { 0.44_f32 } else { 0.36_f32 }),
                ))
                .corner_radius(7)
                .inner_margin(egui::Margin {
                    left: 15,
                    right: 11,
                    top: 8,
                    bottom: 8,
                }),
            TurnVoice::Agreement => egui::Frame::new()
                .fill(p.panel.lerp_to_gamma(
                    PURPLE,
                    if dark { 0.08_f32 } else { 0.05_f32 },
                ))
                .stroke(Stroke::new(
                    1.0_f32,
                    folio_ink.gamma_multiply(if dark { 0.38_f32 } else { 0.30_f32 }),
                ))
                .corner_radius(6)
                .inner_margin(egui::Margin {
                    left: 16,
                    right: 11,
                    top: 8,
                    bottom: 8,
                }),
            TurnVoice::System => egui::Frame::new()
                .fill(accent.map_or(
                    Color32::TRANSPARENT,
                    |c| c.gamma_multiply(if dark { 0.055_f32 } else { 0.04_f32 }),
                ))
                .corner_radius(5)
                .inner_margin(egui::Margin {
                    left: if accent.is_some() { 12 } else { 4 },
                    right: 6,
                    top: 5,
                    bottom: 5,
                }),
        };
        let mut action = None;
        let mut aura_painter = None;
        let mut wash_slot = None;
        let row = frame.show(ui, |ui| {
            if voice == TurnVoice::Dialogue {
                let inner_painter = ui.painter().clone();
                wash_slot = Some(inner_painter.add(egui::Shape::Noop));
                aura_painter = Some(inner_painter);
            }
            ui.set_min_width(ui.available_width());
            enum CardVoice {
                Dialogue,
                Challenge,
                Agreement,
                System,
            }
            let card_voice = match voice {
                TurnVoice::ToolAction => {
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_top(|ui| {
                            let time_width = 62.0_f32;
                            let info_width =
                                (ui.available_width() - time_width - ui.spacing().item_spacing.x)
                                    .max(26.0_f32);
                            ui.allocate_ui_with_layout(
                                egui::vec2(info_width, 0.0_f32),
                                egui::Layout::left_to_right(egui::Align::Center)
                                    .with_main_wrap(true),
                                |ui| {
                                    ui.set_min_width(info_width);
                                    if self.live_board.hold.is_some_and(|h| h.at == seq) {
                                        theme::badge(ui, &format!("#{seq}"), p.accent);
                                    }
                                    mono_stamp(
                                        ui,
                                        "TOOL",
                                        if problem { PEER_CONCERN_COLOR } else { p.muted },
                                    );
                                    let tool_name = s(body, "tool");
                                    if !tool_name.is_empty() {
                                        let op_name = tool_result::operation_name(tool_name);
                                        let lbl = ui.label(
                                            design::semibold(op_name, 12.5_f32).color(p.text),
                                        );
                                        if op_name != tool_name {
                                            lbl.on_hover_text(tool_name);
                                        }
                                    }
                                    if let Some(cmd) = command_card_summary(event, p) {
                                        if !cmd.program.is_empty() {
                                            compact_pill(
                                                ui,
                                                &cmd.program,
                                                TEAL,
                                                true,
                                                &cmd.full_program,
                                            );
                                        }
                                        compact_pill(
                                            ui,
                                            &cmd.status,
                                            cmd.status_color,
                                            true,
                                            &format!(
                                                "{} · {}",
                                                tool_result::operation_name(tool_name),
                                                s(result, "label")
                                            ),
                                        );
                                        if let Some((base, full_path, obj)) = cmd.lead_output {
                                            let (_, tag_col) = widgets::format_pill(&full_path);
                                            let out_lbl = if cmd.output_count > 1 {
                                                format!(
                                                    "→ {base} +{}",
                                                    cmd.output_count - 1
                                                )
                                            } else {
                                                format!("→ {base}")
                                            };
                                            if let Some(receipt) = cmd.receipt {
                                                if ui
                                                    .add(
                                                        egui::Label::new(
                                                            RichText::new(&out_lbl)
                                                                .monospace()
                                                                .size(11.5_f32)
                                                                .color(p.ink(tag_col)),
                                                        )
                                                        .sense(egui::Sense::click()),
                                                    )
                                                    .on_hover_cursor(
                                                        egui::CursorIcon::PointingHand,
                                                    )
                                                    .on_hover_text(format!(
                                                        "Produced file: {full_path}\nClick to inspect"
                                                    ))
                                                    .clicked()
                                                {
                                                    action = Some(EventAction::SourceFile {
                                                        source: receipt,
                                                        object: obj,
                                                        name: full_path,
                                                    });
                                                }
                                            } else {
                                                compact_pill(
                                                    ui,
                                                    &out_lbl,
                                                    tag_col,
                                                    true,
                                                    &full_path,
                                                );
                                            }
                                        }
                                    } else {
                                        if let Some(code) = result["exit_code"].as_i64() {
                                            compact_pill(
                                                ui,
                                                &if code == 0 {
                                                    "✓ 0".to_owned()
                                                } else {
                                                    format!("✗ {code}")
                                                },
                                                if code == 0 {
                                                    theme::GREEN
                                                } else {
                                                    PEER_CONCERN_COLOR
                                                },
                                                true,
                                                &format!("Exited with code {code}"),
                                            );
                                        }
                                        if let Some(path) = result["file_path"]
                                            .as_str()
                                            .filter(|v| !v.is_empty())
                                        {
                                            let filename = desktop_fmt::short_path_leaf(path);
                                            let (tag, tag_color) = widgets::format_pill(path);
                                            compact_pill(
                                                ui,
                                                &format!("{tag} · {}", excerpt(filename, 26)),
                                                tag_color,
                                                false,
                                                path,
                                            );
                                        } else if problem {
                                            let status = s(result, "label");
                                            let label = if status.is_empty() {
                                                "Failed".to_owned()
                                            } else {
                                                excerpt(status, 28)
                                            };
                                            compact_pill(
                                                ui,
                                                &label,
                                                PEER_CONCERN_COLOR,
                                                false,
                                                status,
                                            );
                                        } else {
                                            let status = s(result, "label");
                                            if !status.is_empty() && status != "Recorded" {
                                                let tint = match status {
                                                    "Superseded before dispatch"
                                                    | "Cancellation requested" => p.muted,
                                                    _ => TEAL,
                                                };
                                                compact_pill(
                                                    ui,
                                                    &excerpt(status, 32),
                                                    tint,
                                                    false,
                                                    status,
                                                );
                                            }
                                        }
                                    }
                                    if let Some(ms) = result["elapsed_milliseconds"].as_u64() {
                                        ui.label(
                                            RichText::new(desktop_fmt::format_elapsed_ms(ms))
                                                .monospace()
                                                .size(11.0_f32)
                                                .color(p.muted),
                                        );
                                    }
                                    if persona {
                                        let (sig_rect, sig_resp) = ui.allocate_exact_size(
                                            egui::Vec2::splat(18.0_f32),
                                            egui::Sense::click(),
                                        );
                                        self.paint_persona_sigil(
                                            ui,
                                            sig_rect,
                                            actor,
                                            Some(self.work.as_str()),
                                        );
                                        if sig_resp
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!("Open {who}"))
                                            .clicked()
                                        {
                                            action = Some(EventAction::Profile(actor.into()));
                                        }
                                    }
                                    let actor_resp = ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new(&who).size(12.0_f32).color(tint),
                                            )
                                            .sense(if persona {
                                                egui::Sense::click()
                                            } else {
                                                egui::Sense::hover()
                                            }),
                                        )
                                        .on_hover_text(if persona {
                                            format!("Open {who}")
                                        } else {
                                            actor.to_owned()
                                        });
                                    if persona && actor_resp.clicked() {
                                        action = Some(EventAction::Profile(actor.into()));
                                    }
                                },
                            );
                            timeline_timestamp(ui, event, seq, p, &mut action);
                        });
                        self.timeline_event_body(
                            ui,
                            event,
                            p,
                            seq,
                            kind,
                            actor,
                            &who,
                            persona,
                            voice,
                            &mut action,
                        );
                    });
                    return;
                }
                TurnVoice::Dialogue => CardVoice::Dialogue,
                TurnVoice::Challenge => CardVoice::Challenge,
                TurnVoice::Agreement => CardVoice::Agreement,
                TurnVoice::System => CardVoice::System,
            };
            let avatar_size = match card_voice {
                CardVoice::Dialogue => 30.0_f32,
                CardVoice::Challenge | CardVoice::Agreement | CardVoice::System => 26.0_f32,
            };
            ui.horizontal_top(|ui| {
                if persona {
                    let (sig_rect, sig_resp) = ui.allocate_exact_size(
                        egui::Vec2::splat(avatar_size),
                        egui::Sense::click(),
                    );
                    self.paint_persona_sigil(ui, sig_rect, actor, Some(self.work.as_str()));
                    if sig_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(format!("Open {who}"))
                        .clicked()
                    {
                        action = Some(EventAction::Profile(actor.into()));
                    }
                } else {
                    let (r, _) = ui.allocate_exact_size(
                        egui::vec2(avatar_size, avatar_size),
                        egui::Sense::hover(),
                    );
                    ui.painter()
                        .circle_filled(r.center(), avatar_size * 0.5_f32, p.header);
                    theme::paint_icon(
                        ui.painter(),
                        r.shrink(5.0_f32),
                        if runtime {
                            Icon::Activity
                        } else {
                            Icon::People
                        },
                        tint,
                    );
                }
                ui.vertical(|ui| {
                    let body_col_w = ui
                        .available_width()
                        .min((ui.clip_rect().right() - ui.cursor().left()).max(60.0_f32))
                        .max(60.0_f32);
                    ui.set_width(body_col_w);
                    ui.set_max_width(body_col_w);
                    let time_width = 62.0_f32;
                    match card_voice {
                        CardVoice::Dialogue => {
                            ui.horizontal_top(|ui| {
                                let info_width = (ui.available_width()
                                    - time_width
                                    - ui.spacing().item_spacing.x)
                                    .max(26.0_f32);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(info_width, 0.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center)
                                        .with_main_wrap(true),
                                    |ui| {
                                        ui.set_min_width(info_width);
                                        if self.live_board.hold.is_some_and(|h| h.at == seq) {
                                            theme::badge(ui, &format!("#{seq}"), p.accent);
                                        }
                                        ui.label(
                                            design::semibold(&who, theme::SUBHEADING_TEXT)
                                                .color(tint),
                                        )
                                        .on_hover_text(actor);
                                        let to = recipient(event);
                                        if broadcast {
                                            broadcast_chip(ui);
                                        } else if !to.is_empty() {
                                            let (to_label, to_color, to_hover) = if to == "user" {
                                                (
                                                    "→ You".to_owned(),
                                                    theme::ACCENT,
                                                    "Sent to you (Workspace inbox)".to_owned(),
                                                )
                                            } else if kind == "user_message"
                                                && feedback_reference(event).is_none()
                                                && body["human_request"].is_null()
                                            {
                                                let lbl = self.label(to);
                                                (
                                                    format!("→ {lbl}"),
                                                    self.color(to),
                                                    format!("Addressed to {lbl} ({to})"),
                                                )
                                            } else {
                                                (
                                                    format!("→ {}", self.label(to)),
                                                    self.color(to),
                                                    to.to_owned(),
                                                )
                                            };
                                            compact_pill(ui, &to_label, to_color, false, &to_hover);
                                        }
                                        if feedback_reference(event).is_some() {
                                            ui.label(
                                                RichText::new("package feedback")
                                                    .size(12.0_f32)
                                                    .color(p.muted),
                                            );
                                        } else if kind == "user_message"
                                            && s(body, "text").trim().is_empty()
                                        {
                                            let files = human_file_count(event);
                                            if files > 0 {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "sent {}",
                                                        counted(files as u64, "file", "files")
                                                    ))
                                                    .size(12.0_f32)
                                                    .color(p.muted),
                                                );
                                            }
                                        } else if matches!(kind, "reply" | "request_reply") {
                                            ui.label(
                                                RichText::new("replied")
                                                    .size(12.0_f32)
                                                    .color(p.muted),
                                            );
                                        }
                                    },
                                );
                                timeline_timestamp(ui, event, seq, p, &mut action);
                            });
                            if persona {
                                if let Some((whisper, _, is_ctx)) = self
                                    .live_board
                                    .stance_whispers
                                    .lookup(s(event, "invocation"), actor)
                                {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                        ui.label(
                                            RichText::new("↳")
                                                .size(11.0_f32)
                                                .color(p.muted),
                                        );
                                        ui.label(
                                            RichText::new(whisper)
                                                .size(11.0_f32)
                                                .color(p.ink(TEAL)),
                                        )
                                        .on_hover_text(if is_ctx {
                                            "Passing weather · recorded leading drives steering this turn"
                                        } else {
                                            "Enduring baseline · recorded leading drives steering this turn"
                                        });
                                    });
                                }
                            }
                        }
                        CardVoice::Challenge => {
                            let eyebrow_text = match kind {
                                "package_review" => "PEER REVIEW",
                                "dissent" => "CHALLENGE",
                                "decision_rejected" => "REJECTED",
                                _ => "CHALLENGE",
                            };
                            ui.horizontal_top(|ui| {
                                let info_width = (ui.available_width()
                                    - time_width
                                    - ui.spacing().item_spacing.x)
                                    .max(26.0_f32);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(info_width, 0.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center)
                                        .with_main_wrap(true),
                                    |ui| {
                                        ui.set_min_width(info_width);
                                        if self.live_board.hold.is_some_and(|h| h.at == seq) {
                                            theme::badge(ui, &format!("#{seq}"), p.accent);
                                        }
                                        ui.label(
                                            design::mono_bold(eyebrow_text, 10.5_f32)
                                                .extra_letter_spacing(1.1_f32)
                                                .color(challenge_ink),
                                        );
                                        if kind == "package_review" {
                                            if let Some(verdict) = body["verdict"].as_str() {
                                                let color = match verdict {
                                                    "concern" => PEER_CONCERN_COLOR,
                                                    "supported" => TEAL,
                                                    _ => p.muted,
                                                };
                                                theme::badge(ui, &title(verdict), color);
                                            }
                                        }
                                    },
                                );
                                timeline_timestamp(ui, event, seq, p, &mut action);
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label(design::semibold(&who, 14.0_f32).color(tint))
                                    .on_hover_text(actor);
                                if !heading.is_empty() {
                                    ui.label(
                                        RichText::new(&heading).size(13.0_f32).color(p.muted),
                                    );
                                }
                            });
                        }
                        CardVoice::Agreement => {
                            let (verdict_label, verdict_color) = if kind == "agreement_proposed" {
                                ("Proposed", PURPLE)
                            } else {
                                match s(body, "position") {
                                    "endorse" => ("Endorsed", TEAL),
                                    "dissent" => ("Dissented", PEER_CONCERN_COLOR),
                                    "withdraw" => ("Withdrew", theme::ACCENT),
                                    _ => ("Responded", PURPLE),
                                }
                            };
                            ui.horizontal_top(|ui| {
                                let info_width = (ui.available_width()
                                    - time_width
                                    - ui.spacing().item_spacing.x)
                                    .max(26.0_f32);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(info_width, 0.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center)
                                        .with_main_wrap(true),
                                    |ui| {
                                        ui.set_min_width(info_width);
                                        if self.live_board.hold.is_some_and(|h| h.at == seq) {
                                            theme::badge(ui, &format!("#{seq}"), p.accent);
                                        }
                                        mono_stamp(ui, "AGREEMENT", PURPLE);
                                        theme::badge(ui, verdict_label, verdict_color);
                                    },
                                );
                                timeline_timestamp(ui, event, seq, p, &mut action);
                            });
                            ui.horizontal_wrapped(|ui| {
                                ui.label(design::semibold(&who, 14.0_f32).color(tint))
                                    .on_hover_text(actor);
                                if !heading.is_empty() {
                                    ui.label(
                                        RichText::new(&heading).size(13.0_f32).color(p.muted),
                                    );
                                }
                            });
                        }
                        CardVoice::System => {
                            ui.horizontal_top(|ui| {
                                let info_width = (ui.available_width()
                                    - time_width
                                    - ui.spacing().item_spacing.x)
                                    .max(26.0_f32);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(info_width, 0.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center)
                                        .with_main_wrap(true),
                                    |ui| {
                                        ui.set_min_width(info_width);
                                        if self.live_board.hold.is_some_and(|h| h.at == seq) {
                                            theme::badge(ui, &format!("#{seq}"), p.accent);
                                        }
                                        if kind.starts_with("delegated_") {
                                            let stamp_lbl = if kind == "delegated_consultation" {
                                                "CONSULT"
                                            } else {
                                                "WORKCELL"
                                            };
                                            mono_stamp(ui, stamp_lbl, TEAL);
                                        }
                                        ui.label(design::semibold(&who, 14.0_f32).color(tint))
                                            .on_hover_text(actor);
                                        if kind.starts_with("delegated_") {
                                            let task_id = body["task_id"]
                                                .as_str()
                                                .filter(|v| !v.trim().is_empty())
                                                .or_else(|| actor.strip_prefix("workcell:"));
                                            let matched_wc = task_id.and_then(|tid| {
                                                self.stage
                                                    .model
                                                    .work(&self.work)
                                                    .and_then(|w| {
                                                        w.delegated_tasks
                                                            .iter()
                                                            .find(|t| t.task_id == tid)
                                                    })
                                                    .or_else(|| {
                                                        self.stage
                                                            .model
                                                            .active_workcells
                                                            .iter()
                                                            .find(|t| t.task_id == tid)
                                                    })
                                            });
                                            let surface_str = body["surface"]
                                                .as_str()
                                                .map(humanize_acp_surface)
                                                .filter(|s| !s.is_empty())
                                                .or_else(|| {
                                                    matched_wc.and_then(|wc| {
                                                        let sl = wc.surface_label.trim();
                                                        if !sl.is_empty() {
                                                            Some(sl)
                                                        } else if !wc.surface.trim().is_empty() {
                                                            Some(humanize_acp_surface(&wc.surface))
                                                        } else {
                                                            None
                                                        }
                                                    })
                                                });
                                            let model_name_str = body["effective_model_name"]
                                                .as_str()
                                                .filter(|s| !s.trim().is_empty())
                                                .or_else(|| {
                                                    matched_wc.and_then(|wc| {
                                                        wc.model_name
                                                            .as_deref()
                                                            .map(str::trim)
                                                            .filter(|s| !s.is_empty())
                                                    })
                                                });
                                            let model_id_str = body["effective_model"]
                                                .as_str()
                                                .or_else(|| body["model"].as_str())
                                                .filter(|s| !s.trim().is_empty())
                                                .or_else(|| {
                                                    matched_wc.and_then(|wc| {
                                                        wc.model_id
                                                            .as_deref()
                                                            .map(str::trim)
                                                            .filter(|s| !s.is_empty())
                                                    })
                                                });
                                            let raw_m = model_name_str
                                                .or(model_id_str)
                                                .or_else(|| {
                                                    matched_wc.and_then(|wc| wc.display_model())
                                                });
                                            let short_m = raw_m
                                                .map(design::short_model_badge)
                                                .filter(|s| !s.is_empty());
                                            let pill_txt = match (surface_str, short_m.as_deref()) {
                                                (Some(s), Some(m)) => Some(format!("{s} · {m}")),
                                                (Some(s), None) => Some(s.to_owned()),
                                                (None, Some(m)) => Some(m.to_owned()),
                                                (None, None) => None,
                                            };
                                            if let Some(txt) = pill_txt {
                                                let hover = match (model_name_str, model_id_str) {
                                                    (Some(n), Some(id))
                                                        if !n.eq_ignore_ascii_case(id) =>
                                                    {
                                                        format!("Model: {n} ({id})")
                                                    }
                                                    (Some(n), _) => format!("Model: {n}"),
                                                    (None, Some(id)) => format!("Model: {id}"),
                                                    (None, None) => txt.clone(),
                                                };
                                                compact_pill(ui, &txt, TEAL, false, &hover);
                                            }
                                        }
                                        if !heading.is_empty() {
                                            ui.label(
                                                RichText::new(&heading)
                                                    .size(13.0_f32)
                                                    .color(p.muted),
                                            );
                                        }
                                    },
                                );
                                timeline_timestamp(ui, event, seq, p, &mut action);
                            });
                        }
                    }
                    self.timeline_event_body(
                        ui,
                        event,
                        p,
                        seq,
                        kind,
                        actor,
                        &who,
                        persona,
                        voice,
                        &mut action,
                    );
                });
            });
        });
        let rect = row.response.rect.shrink(1.0_f32);
        match voice {
            TurnVoice::Dialogue => {
                if let (Some(painter), Some(slot)) = (aura_painter, wash_slot) {
                    let wash_alpha = if dark { 0.05_f32 } else { 0.035_f32 };
                    let wash_rect = egui::Rect::from_min_max(
                        rect.left_top(),
                        egui::pos2((rect.left() + 11.0_f32).min(rect.right()), rect.bottom()),
                    );
                    painter.set(
                        slot,
                        egui::Shape::Rect(egui::epaint::RectShape::filled(
                            wash_rect,
                            egui::CornerRadius {
                                nw: 6,
                                sw: 6,
                                ..Default::default()
                            },
                            dialogue_rail_ink.gamma_multiply(wash_alpha),
                        )),
                    );
                }
                let bar_bottom = (rect.bottom() - 7.0_f32).max(rect.top() + 11.0_f32);
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(rect.left() + 3.0_f32, rect.top() + 7.0_f32),
                        egui::pos2(rect.left() + 6.0_f32, bar_bottom),
                    ),
                    1.5_f32,
                    dialogue_rail_ink,
                );
            }
            TurnVoice::ToolAction => {
                if problem {
                    // ToolAction cards carry a 12px outer gutter, so anchor the
                    // rail to the card edge rather than the response rect.
                    let card_left = row.response.rect.left() + 12.0_f32;
                    let bar_bottom = (rect.bottom() - 5.0_f32).max(rect.top() + 9.0_f32);
                    ui.painter().rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(card_left + 3.0_f32, rect.top() + 5.0_f32),
                            egui::pos2(card_left + 5.5_f32, bar_bottom),
                        ),
                        1.25_f32,
                        p.ink(PEER_CONCERN_COLOR),
                    );
                }
            }
            TurnVoice::Challenge => {
                let bar_bottom = (rect.bottom() - 6.0_f32).max(rect.top() + 10.0_f32);
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(rect.left() + 3.0_f32, rect.top() + 6.0_f32),
                        egui::pos2(rect.left() + 6.0_f32, bar_bottom),
                    ),
                    1.5_f32,
                    challenge_ink,
                );
            }
            TurnVoice::Agreement => {
                let outer_bottom = (rect.bottom() - 7.0_f32).max(rect.top() + 11.0_f32);
                let inner_bottom = (rect.bottom() - 9.0_f32).max(rect.top() + 11.0_f32);
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(rect.left() + 3.5_f32, rect.top() + 7.0_f32),
                        egui::pos2(rect.left() + 5.0_f32, outer_bottom),
                    ),
                    0.75_f32,
                    folio_ink,
                );
                ui.painter().rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(rect.left() + 7.0_f32, rect.top() + 9.0_f32),
                        egui::pos2(rect.left() + 8.0_f32, inner_bottom),
                    ),
                    0.5_f32,
                    folio_ink.gamma_multiply(0.55_f32),
                );
            }
            TurnVoice::System => {
                if let Some(bar_color) = accent {
                    let bar_bottom = (rect.bottom() - 4.0_f32).max(rect.top() + 8.0_f32);
                    ui.painter().rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(rect.left() + 2.0_f32, rect.top() + 4.0_f32),
                            egui::pos2(rect.left() + 4.5_f32, bar_bottom),
                        ),
                        1.25_f32,
                        bar_color,
                    );
                } else {
                    let r = row.response.rect;
                    ui.painter().hline(
                        r.left()..=r.right(),
                        r.bottom() + 2.0_f32,
                        Stroke::new(0.75_f32, p.border.gamma_multiply(0.55_f32)),
                    );
                }
            }
        }
        action
    }

    #[allow(clippy::too_many_arguments)]
    fn timeline_event_body(
        &self,
        ui: &mut Ui,
        event: &Value,
        p: theme::Palette,
        seq: i64,
        kind: &str,
        actor: &str,
        who: &str,
        persona: bool,
        voice: TurnVoice,
        action: &mut Option<EventAction>,
    ) {
        let body = &event["body"];
        let result = &event["tool_outcome"];
        let reference = || format!("experience:event-{seq}@1");
        if matches!(kind, "agreement_proposed" | "agreement_response") {
            if let Some(edition) = body["agreement"].as_str().or(body["reference"].as_str()) {
                if text_action(ui, "Read agreement edition").clicked() {
                    *action = Some(EventAction::Agreement(edition.into()));
                }
            }
        }
        if let Some(package) = feedback_reference(event) {
            let title = self.feedback_title(event, package);
            if live_composer::feedback_link(ui, title, package, 3).clicked() {
                *action = Some(EventAction::Package(package.into()));
            }
        }
        let text = event_text(event);
        let original = matches!(kind, "reply" | "message" | "user_message")
            .then(|| body["text"].as_str())
            .flatten()
            .filter(|v| !v.is_empty());
        let expanded = self.live_board.expanded == Some(seq);
        let limit = if ui.available_width() < 400.0_f32 {
            145
        } else {
            220
        };
        let delivery_supported_use = matches!(kind, "delivery" | "request_delivery")
            .then(|| {
                body["record"]["supported_use"]
                    .as_str()
                    .or_else(|| body["supported_use"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .flatten();
        let full_text = text.lines().nth(1).is_some()
            || text.chars().nth(limit).is_some()
            || delivery_supported_use
                .is_some_and(|su| su.lines().nth(1).is_some() || su.chars().nth(limit).is_some());
        if !text.is_empty() {
            if expanded {
                if let Some(original) = original {
                    let id =
                        egui::Id::new(("message-edition", &self.root, seq, s(event, "digest")));
                    document::message_edition(ui, id, original, !full_text);
                } else {
                    document::message_markdown(ui, text);
                }
            } else {
                let (collapsed_text, object_refs) = collapse_object_hashes(text);
                let preview = document::excerpt(&collapsed_text, limit);
                let preview_size = if voice == TurnVoice::ToolAction {
                    12.5_f32
                } else {
                    14.5_f32
                };
                ui.add(egui::Label::new(RichText::new(preview).size(preview_size)).wrap());
                if !object_refs.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                        for obj_ref in &object_refs {
                            let short = obj_ref
                                .strip_prefix("object:")
                                .and_then(|h| h.get(..8))
                                .map(|h| format!("object:{h}…"))
                                .unwrap_or_else(|| obj_ref.clone());
                            let fill = p.field;
                            let resp = egui::Frame::new()
                                .fill(fill)
                                .stroke(Stroke::new(0.75_f32, p.border))
                                .corner_radius(4)
                                .inner_margin(egui::Margin::symmetric(6, 1))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(&short)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.ink(p.accent)),
                                    );
                                })
                                .response
                                .interact(egui::Sense::click())
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("{obj_ref}\nClick to inspect object"));
                            if resp.clicked() {
                                *action = Some(EventAction::Open(obj_ref.clone()));
                            }
                        }
                    });
                }
            }
            if let Some(r) = self.message_editions(ui, text) {
                *action = Some(if r.starts_with("delivery:") {
                    EventAction::Package(r)
                } else {
                    EventAction::Open(r)
                });
            }
        }
        if matches!(kind, "delivery" | "request_delivery") {
            let rec = &body["record"];
            if let Some(su) = delivery_supported_use {
                if expanded {
                    document::message_markdown(ui, su);
                } else {
                    let preview = document::excerpt(su, limit);
                    if !preview.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(preview).size(13.0_f32).color(p.muted),
                            )
                            .wrap(),
                        );
                    }
                }
            }
            if let Some(artifacts) = rec["artifacts"]
                .as_array()
                .or_else(|| body["artifacts"].as_array())
                .filter(|a| !a.is_empty())
            {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    for href in artifacts.iter().filter_map(Value::as_str).take(6) {
                        let path = self
                            .snapshot
                            .assets
                            .iter()
                            .find(|a| a["reference"] == href)
                            .map(|a| s(&a["body"], "path"))
                            .filter(|p| !p.is_empty())
                            .unwrap_or(href);
                        let leaf = desktop_fmt::short_path_leaf(path);
                        let (tag, tag_color) = widgets::format_pill(path);
                        theme::badge(ui, tag, tag_color);
                        if ui
                            .add(
                                egui::Label::new(
                                    design::mono_bold(leaf, 12.5_f32).color(p.ink(p.accent)),
                                )
                                .truncate()
                                .sense(egui::Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!("{path}\n{href}\nClick to open file"))
                            .clicked()
                        {
                            *action = Some(EventAction::Open(href.into()));
                        }
                    }
                    if artifacts.len() > 6 {
                        ui.weak(
                            RichText::new(format!("+{} more", artifacts.len() - 6)).small(),
                        );
                    }
                });
            }
        }
        if kind == "tool_result" {
            let tool = s(body, "tool");
            let show_program_without_args = !matches!(tool, "command.local" | "command.run");
            tool_result::show_command_snippet(ui, tool, result, p, show_program_without_args);
        }
        if let Some(file) = result["file_reference"].as_str() {
            let path = result["file_path"].as_str().unwrap_or(file);
            let (tag, tag_color) = widgets::format_pill(path);
            ui.horizontal(|ui| {
                theme::glyph(ui, Icon::Files, p.ink(tag_color));
                theme::badge(ui, tag, tag_color);
                if ui
                    .add(
                        egui::Label::new(
                            design::mono_bold(path, 13.0_f32).color(p.ink(p.accent)),
                        )
                            .truncate()
                            .sense(egui::Sense::click()),
                    )
                    .on_hover_text(format!("{path}\n{file}"))
                    .clicked()
                {
                    *action = Some(EventAction::Open(file.into()));
                }
            });
        }
        if let Some(page) = result.get("register_page") {
            if let Some(reference) = outside_lookup::show(ui, self, event, page) {
                *action = Some(EventAction::Open(reference));
            }
        }
        if let Some((run, files)) = captured_files(event) {
            egui::CollapsingHeader::new(format!("Captured files · {}", files.len()))
                .id_salt(("command-outputs", seq))
                .default_open(self.live_board.filter == Filter::Files)
                .show(ui, |ui| {
                    ui.small("Working files saved with this run");
                    for (name, file) in files {
                        let Some(object) = file["object"].as_str() else {
                            continue;
                        };
                        let (tag, tag_color) = widgets::format_pill(name);
                        ui.horizontal_wrapped(|ui| {
                            theme::glyph(ui, Icon::Files, p.ink(tag_color));
                            theme::badge(ui, tag, tag_color);
                            if ui
                                .link(name)
                                .on_hover_text(format!("{run}\n{object}"))
                                .clicked()
                            {
                                *action = Some(EventAction::SourceFile {
                                    source: run.into(),
                                    object: object.into(),
                                    name: name.clone(),
                                });
                            }
                            if let Some(bytes) = file["bytes"].as_u64() {
                                ui.weak(RichText::new(desktop_fmt::format_bytes(bytes)).small());
                            }
                        });
                    }
                });
        }
        if let (Some(zip), Some(manifest)) = (
            result["captured_zip"].as_str(),
            result["member_manifest"].as_str(),
        ) {
            ui.horizontal_wrapped(|ui| {
                if text_action(ui, "Inspect captured ZIP").clicked() {
                    *action = Some(EventAction::SourceFile {
                        source: s(result, "result").into(),
                        object: zip.into(),
                        name: "Project.zip".into(),
                    });
                }
                if text_action(ui, "Member checksums").clicked() {
                    *action = Some(EventAction::Open(manifest.into()));
                }
                ui.small("Review copy · not an issued delivery");
            });
        }
        if let Some(url) = result["requested_url"].as_str() {
            let final_url = result["final_url"].as_str().unwrap_or(url);
            ui.add(egui::Label::new(RichText::new(final_url).small()).truncate())
                .on_hover_text(if url == final_url {
                    url.to_owned()
                } else {
                    format!("Requested: {url}\nReturned by: {final_url}")
                });
            ui.horizontal_wrapped(|ui| {
                if let Some(object) = result["retrieved_object"].as_str() {
                    if text_action(ui, "Inspect returned file")
                        .on_hover_text(object)
                        .clicked()
                    {
                        *action = Some(EventAction::Open(object.into()));
                    }
                }
                if let Some(n) = result["received_bytes"].as_u64() {
                    ui.small(desktop_fmt::format_bytes(n));
                }
                if let Some(t) = result["content_type"].as_str() {
                    ui.small(format!("Server type: {t}"));
                }
            });
        }
        if human_file_count(event) > 0 {
            let source = reference();
            if let Some((object, name)) =
                super::overview::source_file_links(ui, &body["attachments"], &source)
            {
                *action = Some(EventAction::SourceFile {
                    source,
                    object,
                    name,
                });
            }
        }
        let launcher_path = result["local_launcher"]["path"].as_str();
        let project_inputs = result["project_inputs"]
            .as_object()
            .filter(|m| !m.is_empty());
        let working_sources = result["project_view"].as_str().and_then(|view| {
            result["open_sources"]
                .as_array()
                .filter(|files| !files.is_empty())
                .map(|files| (view, files))
        });
        let raw_tool_receipt = (kind == "tool_result")
            .then(|| result["result"].as_str())
            .flatten();
        if launcher_path.is_some()
            || project_inputs.is_some()
            || working_sources.is_some()
            || raw_tool_receipt.is_some()
        {
            egui::CollapsingHeader::new(
                RichText::new("Technical details")
                    .size(12.0_f32)
                    .color(p.muted),
            )
            .id_salt(("technical-details", seq))
            .default_open(false)
            .show(ui, |ui| {
                let mut wrote_section = false;
                if let Some(path) = launcher_path {
                    ui.label(
                        design::semibold("Configured program launcher", 12.0_f32).color(p.text),
                    );
                    ui.monospace(path);
                    if let Some(hash) = result["local_launcher"]["sha256_before_launch"].as_str() {
                        ui.small(format!("SHA-256 before launch: {hash}"));
                    }
                    ui.weak("Process status refers to the launcher. The receipt does not enumerate the files or services its child used.");
                    wrote_section = true;
                }
                if let Some(inputs) = project_inputs {
                    if wrote_section {
                        ui.add_space(4.0_f32);
                        design::divider_h(ui);
                        ui.add_space(4.0_f32);
                    }
                    ui.label(
                        design::semibold(format!("Project inputs · {}", inputs.len()), 12.0_f32)
                            .color(p.text),
                    );
                    ui.weak("Observed before launch. Later edits in the shared directory do not change these input bytes.");
                    for (name, input) in inputs {
                        let Some(object) = input["object"].as_str() else {
                            continue;
                        };
                        let (tag, tag_color) = widgets::format_pill(name);
                        ui.horizontal_wrapped(|ui| {
                            theme::badge(ui, tag, tag_color);
                            if ui.link(name).on_hover_text(s(input, "reference")).clicked() {
                                *action = Some(EventAction::SourceFile {
                                    source: s(result, "receipt").into(),
                                    object: object.into(),
                                    name: name.clone(),
                                });
                            }
                            ui.small(match s(input, "staging") {
                                "created" => "Created",
                                "present_identical" => "Already present · identical",
                                _ => "Recorded input",
                            });
                        });
                    }
                    wrote_section = true;
                }
                if let Some((view, files)) = working_sources {
                    if wrote_section {
                        ui.add_space(4.0_f32);
                        design::divider_h(ui);
                        ui.add_space(4.0_f32);
                    }
                    ui.label(
                        design::semibold(format!("Working sources · {}", files.len()), 12.0_f32)
                            .color(p.text),
                    );
                    ui.weak("Frozen for this persona’s later decisions. Open a name to inspect the complete captured file.");
                    for f in files {
                        let (Some(name), Some(object)) =
                            (f["path"].as_str(), f["reference"].as_str())
                        else {
                            continue;
                        };
                        let (tag, tag_color) = widgets::format_pill(name);
                        ui.horizontal_wrapped(|ui| {
                            theme::glyph(ui, Icon::Files, p.ink(tag_color));
                            theme::badge(ui, tag, tag_color);
                            if ui.link(name).on_hover_text(object).clicked() {
                                *action = Some(EventAction::SourceFile {
                                    source: view.into(),
                                    object: object.into(),
                                    name: name.into(),
                                });
                            }
                            if f["start"] == 0 && f["end"] == f["bytes"] {
                                ui.small(format!("Whole file · {} B", f["bytes"]));
                            } else {
                                ui.small(format!(
                                    "Bytes {}–{} of {} · end exclusive",
                                    f["start"], f["end"], f["bytes"]
                                ));
                            }
                        });
                    }
                    wrote_section = true;
                }
                if let Some(raw_ref) = raw_tool_receipt {
                    if wrote_section {
                        ui.add_space(4.0_f32);
                        design::divider_h(ui);
                        ui.add_space(4.0_f32);
                    }
                    if provenance_action(ui, "Tool receipt (JSON)")
                        .on_hover_text(raw_ref)
                        .clicked()
                    {
                        *action = Some(EventAction::Open(raw_ref.into()));
                    }
                }
            });
        }
        let human_request_id = matches!(
            kind,
            "human_request"
                | "human_request_packet"
                | "human_request_progress"
                | "human_request_withdrawn"
                | "user_message"
        )
        .then(|| {
            body["human_request"]
                .as_str()
                .or(body["reference"].as_str())
                .and_then(|r| r.strip_prefix("human_request:"))
                .and_then(|r| r.rsplit_once('@'))
                .map(|(id, _)| id)
        })
        .flatten();
        let peer_msg = message_receipt::is_peer_message(event);
        let has_delivery_receipt = peer_msg || (kind == "user_message" && event["invocation"].is_null());
        let has_resume_receipt = kind == "explicit_resume" && event["invocation"].is_null();
        let has_rejection = kind == "decision_rejected";
        let provider_receipt = event["failed_call"]["receipt"].as_str();
        let reply_parent = body["reply_to"].as_str();
        let packet_changes_edition = if kind == "human_request_packet" && human_request_id.is_some()
        {
            body["reference"].as_str()
        } else {
            None
        };
        let has_secondary = has_delivery_receipt
            || has_resume_receipt
            || has_rejection
            || provider_receipt.is_some()
            || reply_parent.is_some()
            || packet_changes_edition.is_some();

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            let mut primary_count = 0usize;
            let sep_primary = |ui: &mut Ui, n: &mut usize| {
                if *n > 0 {
                    ui.label(RichText::new("·").size(11.0_f32).color(p.muted_subtle()));
                }
                *n += 1;
            };
            if full_text || original.is_some() {
                sep_primary(ui, &mut primary_count);
                if text_action(
                    ui,
                    if expanded {
                        "Show less"
                    } else if full_text {
                        "Read more"
                    } else {
                        "Read original"
                    },
                )
                .clicked()
                {
                    *action = Some(EventAction::Expand(if expanded { None } else { Some(seq) }));
                }
            }
            if persona && event["target"] == "user" && matches!(kind, "message" | "reply") {
                sep_primary(ui, &mut primary_count);
                if text_action(ui, "Reply").clicked() {
                    *action = Some(EventAction::Reply(
                        actor.into(),
                        reference(),
                        document::excerpt(text, 180),
                    ));
                }
            } else if persona
                && matches!(
                    kind,
                    "message" | "reply" | "request_reply" | "requester_message"
                )
                && self.records("participation").iter().any(|r| {
                    let b = &r["body"];
                    b["work"] == self.work
                        && b["persona"] == actor
                        && b["declined"] != true
                        && !b["departure"].is_string()
                        && !b["departure"].is_object()
                        && !b["closed_by_activity"].is_string()
                })
            {
                sep_primary(ui, &mut primary_count);
                if text_action(ui, &format!("Message {who}")).clicked() {
                    *action = Some(EventAction::Address(actor.into()));
                }
            }
            if let Some(id) = human_request_id {
                sep_primary(ui, &mut primary_count);
                if text_action(ui, "Current request →")
                    .on_hover_text("Open the latest status and materials, not the historical edition")
                    .clicked()
                {
                    *action = Some(EventAction::Request(id.into()));
                }
            }
            if kind == "tool_result" {
                if let Some(run) = result["receipt"]
                    .as_str()
                    .filter(|r| r.starts_with("command_run:"))
                {
                    sep_primary(ui, &mut primary_count);
                    let full_prog = tool_result::command_program(result);
                    let prog = full_prog
                        .map(desktop_fmt::short_path_leaf)
                        .filter(|v| !v.is_empty());
                    let out_n = result["outputs"].as_object().map_or(0, |m| m.len());
                    let link_label = match (prog, out_n) {
                        (Some(p_name), n) if n > 0 => format!(
                            "Inspect {} run · {}",
                            excerpt(p_name, 18),
                            counted(n as u64, "output", "outputs")
                        ),
                        (Some(p_name), _) => format!("Inspect {} run", excerpt(p_name, 18)),
                        (None, n) if n > 0 => format!(
                            "Command receipt · {}",
                            counted(n as u64, "output", "outputs")
                        ),
                        (None, _) => "Command receipt".to_owned(),
                    };
                    let tip = full_prog
                        .map_or_else(|| run.to_owned(), |v| format!("{v}\n{run}"));
                    if ui
                        .add_enabled(!self.busy, egui::Link::new(link_label))
                        .on_hover_text(tip)
                        .clicked()
                    {
                        *action = Some(EventAction::CommandReceipt(run.into()));
                    }
                }
                if let Some(pdf) = result["pdf"].as_str() {
                    sep_primary(ui, &mut primary_count);
                    if text_action(ui, "Open printed PDF").clicked() {
                        *action = Some(EventAction::Open(pdf.into()));
                    }
                }
                if let Some(image) = result["page_image"].as_str() {
                    sep_primary(ui, &mut primary_count);
                    if text_action(ui, "Open rendered page").clicked() {
                        *action = Some(EventAction::Open(image.into()));
                    }
                }
            }
            if kind == "package_review" {
                sep_primary(ui, &mut primary_count);
                if text_action(ui, "Read finding")
                    .on_hover_text("Read the published finding and the exact subject it assessed")
                    .clicked()
                {
                    *action = Some(EventAction::Finding {
                        event: seq,
                        digest: s(event, "digest").into(),
                    });
                }
            }
            if matches!(kind, "request_delivery" | "delivery" | "delivery_check") {
                if let Some(package) =
                    body["delivery"].as_str().or(body["reference"].as_str())
                {
                    sep_primary(ui, &mut primary_count);
                    if text_action(ui, "Open package").clicked() {
                        *action = Some(EventAction::Package(package.into()));
                    }
                }
            }
            if has_secondary {
                if primary_count > 0 {
                    design::divider_v(ui, 12.0_f32);
                }
                let mut secondary_count = 0usize;
                let sep_secondary = |ui: &mut Ui, n: &mut usize| {
                    if *n > 0 {
                        ui.label(RichText::new("·").size(11.0_f32).color(p.muted_subtle()));
                    }
                    *n += 1;
                };
                if has_delivery_receipt {
                    sep_secondary(ui, &mut secondary_count);
                    let label = if peer_msg {
                        "Peer exchange"
                    } else if feedback_reference(event).is_some() {
                        "Feedback receipt"
                    } else {
                        "Delivery status"
                    };
                    if provenance_action(ui, label).clicked() {
                        *action = Some(EventAction::Receipt(seq));
                    }
                }
                if has_resume_receipt {
                    sep_secondary(ui, &mut secondary_count);
                    if provenance_action(ui, "Decision request receipt").clicked() {
                        *action = Some(EventAction::Receipt(seq));
                    }
                }
                if has_rejection {
                    sep_secondary(ui, &mut secondary_count);
                    if provenance_action(ui, "Inspect rejected response").clicked() {
                        *action = Some(EventAction::Rejection(seq));
                    }
                }
                if let Some(reference) = provider_receipt {
                    sep_secondary(ui, &mut secondary_count);
                    if provenance_action(ui, "Provider receipt")
                        .on_hover_text(reference)
                        .clicked()
                    {
                        *action = Some(EventAction::Open(reference.into()));
                    }
                }
                if let Some(parent) = reply_parent {
                    sep_secondary(ui, &mut secondary_count);
                    let parent_seq = parent
                        .strip_prefix("experience:event-")
                        .and_then(|r| r.split('@').next())
                        .and_then(|n| n.parse::<i64>().ok());
                    let parent_actor = parent_seq.and_then(|pseq| {
                        self.events
                            .iter()
                            .rev()
                            .find(|e| e["event"].as_i64() == Some(pseq))
                            .map(|e| self.event_author(e))
                    });
                    let reply_lbl = match parent_actor {
                        Some(ref pa) if !pa.is_empty() => format!("In reply to {pa} ↗"),
                        _ => "Parent turn ↗".to_owned(),
                    };
                    if provenance_action(ui, &reply_lbl)
                        .on_hover_text(parent)
                        .clicked()
                    {
                        *action = Some(EventAction::Open(parent.into()));
                    }
                }
                if let Some(edition) = packet_changes_edition {
                    sep_secondary(ui, &mut secondary_count);
                    if provenance_action(ui, "Packet changes at issue")
                        .on_hover_text(edition)
                        .clicked()
                    {
                        *action = Some(EventAction::PacketChanges {
                            event: seq,
                            edition: edition.into(),
                            work: s(event, "work").into(),
                        });
                    }
                }
            }
        });
    }

    pub(super) fn event_author(&self, event: &Value) -> String {
        let actor = s(event, "actor");
        if let Some(name) = operator_desk::author(event) {
            format!("Operator {name}")
        } else if actor == "runtime" {
            "Runtime".into()
        } else if event["invocation"].is_string() {
            self.label(actor).to_owned()
        } else {
            actor.to_owned()
        }
    }

    pub(super) fn event_heading(&self, event: &Value) -> String {
        let kind = s(event, "kind");
        let body = &event["body"];
        let to = recipient(event);
        let target = match to {
            "user" => "the workspace inbox",
            "*" => "all peers",
            who => self.label(who),
        };
        if feedback_reference(event).is_some() {
            return format!("left package feedback for {target}");
        }
        if kind == "user_message" && s(body, "text").trim().is_empty() {
            let files = human_file_count(event);
            if files > 0 {
                return format!("sent {} to {target}", counted(files as u64, "file", "files"));
            }
        }
        match kind {
            "message" | "user_message" | "requester_message" | "request_message_sent"
                if to == "*" =>
            {
                "broadcast to all peers".into()
            }
            "message" | "user_message" | "requester_message" | "request_message_sent" => {
                format!("sent a message to {target}")
            }
            "reply" | "request_reply" => format!("replied to {target}"),
            "initialization_note" => "recorded an initialization note".into(),
            "human_request" => "asked for outside help".into(),
            "human_request_packet" => "issued files for the outside step".into(),
            "human_request_progress" => "updated a request".into(),
            "human_role_changed" if body["state"] == "left" => "left their task role".into(),
            "human_role_changed" if body["role"] == "owner" => "recorded their part as task owner".into(),
            "human_role_changed" => "recorded their contribution".into(),
            "human_request_withdrawn" => "withdrew a request".into(),
            "invitation" => format!("invited {target}"),
            "invitation_response" if body["accept"] == true => "accepted the invitation".into(),
            "invitation_response" if body["accept"] == false => "declined the invitation".into(),
            "agreement_proposed" => "proposed agreement terms".into(),
            "agreement_response" => match s(body,"position") {
                "endorse" => "endorsed the terms", "dissent" => "dissented from the terms", "withdraw" => "withdrew a position", _ => "responded to the terms",
            }.into(),
            "commitment_changed" => "updated a commitment".into(),
            "contribution_proposal" => format!("proposed a contribution to {target}"),
            "participation_left" => "left the activity".into(),
            "outcome_changed" => "updated an outcome".into(),
            "delivery" if event["target"] == "*" => "announced a delivery".into(),
            "delivery" => format!("delivered a package to {target}"),
            "delivery_check" => "checked an issued package".into(),
            "request_delivery" => format!("returned a delivery to {target}"),
            "package_review" if event["target"] != "*" && body["delivery"].is_string() => format!("returned a finding to {target}"),
            "package_review" => "reviewed a package".into(),
            "user_acceptance" if body["decision"]["accepted"] == true => {
                "accepted a delivery".into()
            }
            "user_acceptance" if body["decision"]["accepted"] == false => {
                "requested delivery changes".into()
            }
            "asset_feedback" => "shared feedback on a file".into(),
            "provider_failure" => format!("reported a provider failure for {target}"),
            "decision_rejected" => format!("rejected a decision from {target}"),
            "explicit_resume" => format!("requested a decision from {target}"),
            "requirements_amended" => "amended the brief".into(),
            "delegated_consultation" => format!("consulted {target}"),
            "delegated_task_claimed" => "claimed delegated workcell task".into(),
            "delegated_task_progress" => "reported workcell progress".into(),
            "delegated_task_completed" => "completed delegated workcell task".into(),
            "delegated_task_cancelled" => "cancelled delegated workcell task".into(),
            "activity_dissolved" => "ended the activity".into(),
            "activity_reopened" => "reopened the activity".into(),
            "tool_result" => {
                let result = &event["tool_outcome"];
                let tool = s(body, "tool");
                match (
                    tool,
                    result["file_reference"].is_string(),
                    s(result, "label"),
                ) {
                    ("workspace.bundle", _, label) => format!("project capture · {label}"),
                    ("workspace.write", _, "" | "Recorded") => "wrote a workspace file".into(),
                    ("workspace.write", _, label) => format!("wrote a workspace file · {label}"),
                    ("workspace.edit", _, "" | "Recorded") => "edited a workspace file".into(),
                    ("workspace.edit", _, label) => format!("edited a workspace file · {label}"),
                    ("web.fetch", _, label) => format!("requested a source · {label}"),
                    ("web.search", _, label) => format!("searched the web · {label}"),
                    ("web.browse", _, label) => format!("browsed a webpage · {label}"),
                    ("document.render_pdf", _, label) if result["page_image"].is_string() => {
                        label.replacen("Rendered", "rendered", 1)
                    }
                    ("document.print_html", _, label) if result["pdf"].is_string() => {
                        label.replacen("Printed", "printed", 1)
                    }
                    ("human.requests", _, label) => format!("checked outside steps · {label}"),
                    ("asset.register", true, _) => "registered a file".into(),
                    ("asset.save", true, _) => "saved a file revision".into(),
                    ("asset.import", true, _) => "imported a file".into(),
                    ("asset.organize", true, _) => "updated a file record".into(),
                    ("command.local" | "command.run", _, label) => {
                        let prog = tool_result::command_program(result)
                            .map(desktop_fmt::short_path_leaf)
                            .filter(|v| !v.is_empty());
                        let out_summary = result["outputs"].as_object().and_then(|m| {
                            let n = m.len();
                            if n == 0 {
                                None
                            } else if n == 1 {
                                m.keys()
                                    .next()
                                    .map(|k| desktop_fmt::short_path_leaf(k).to_owned())
                            } else {
                                Some(counted(n as u64, "file", "files"))
                            }
                        });
                        let exit_tag = if result["timed_out"] == true {
                            "timed out".to_owned()
                        } else if result["cancelled"] == true {
                            "cancelled".to_owned()
                        } else if let Some(code) = result["exit_code"].as_i64() {
                            format!("exit {code}")
                        } else if let Some(sig) = result["signal"].as_i64() {
                            format!("signal {sig}")
                        } else if !label.is_empty() {
                            label.to_owned()
                        } else {
                            "recorded".to_owned()
                        };
                        match (prog, out_summary) {
                            (Some(p_name), Some(out)) => {
                                format!("ran {} → {out} · {exit_tag}", excerpt(p_name, 22))
                            }
                            (Some(p_name), None) => {
                                format!("ran {} · {exit_tag}", excerpt(p_name, 22))
                            }
                            (None, Some(out)) => format!("{tool} → {out} · {exit_tag}"),
                            (None, None) if !label.is_empty() => format!("{tool} · {label}"),
                            (None, None) => format!("used {tool}"),
                        }
                    }
                    (_, true, _) => format!("retained a file with {tool}"),
                    (_, _, "" | "Recorded") => format!("used {tool}"),
                    ("asset.read" | "persona.read", _, label) => format!("used {tool} · {label}"),
                    (_, _, result) => format!("{tool} · {result}"),
                }
            }
            _ => requested_activities::label(kind)
                .map_or_else(|| title(kind), |(name, _)| name.into()),
        }
    }
}

pub(super) fn event_text(event: &Value) -> &str {
    let body = &event["body"];
    if event["kind"] == "human_role_changed" {
        return s(body, "note");
    }
    if event["kind"] == "delivery_check" {
        return s(body, "purpose");
    }
    if let Some(summary) = event["failed_call"]["summary"].as_str() {
        return summary;
    }
    if event["kind"] == "delivery" && body["record"]["title"].is_string() {
        return s(&body["record"], "title");
    }
    if event["kind"] == "user_acceptance" {
        return s(&body["decision"], "reason");
    }
    if event["kind"] == "tool_result" {
        return s(&event["tool_outcome"], "error");
    }
    [
        "text",
        "title",
        "description",
        "commitment",
        "contribution",
        "reason",
        "action",
        "error",
        "criterion",
        "question",
        "summary",
        "milestone",
    ]
    .into_iter()
    .find_map(|key| body[key].as_str().filter(|v| !v.is_empty()))
    .unwrap_or("")
}

fn text_action(ui: &mut Ui, name: &str) -> egui::Response {
    ui.link(RichText::new(name).size(12.0_f32))
}

fn provenance_action(ui: &mut Ui, name: &str) -> egui::Response {
    let p = theme::palette(ui);
    ui.link(RichText::new(name).size(11.5_f32).color(p.muted))
}
