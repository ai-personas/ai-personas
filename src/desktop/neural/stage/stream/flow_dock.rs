//! Interactive `Flow & Outputs` visual signal-flow relay ribbon, expanded
//! tri-stage diagram, command terminal inspector, monospace terminal box,
//! next-turn callout, and exchange response inspector.

use super::super::super::{widgets, TEAL};
use super::super::{
    clock,
    model::{clip, NowState},
    Action, Actions, Focus, View,
};
use super::{
    actor_display_name, actor_tone, clock_hms,
    dock::{
        consume_hwheel_card_step, measure_edge_stepper_rail_w, paint_edge_stepper_rail,
        solve_whole_card_window, WholeCardWindowSpec,
    },
    elide_filename_middle_chars, format_bytes, format_duration_ms, paint_filter_chip,
    paint_persona_filter_chips,
    prose::fit_docked_prose_galley,
    resolve_work_status_chip, sanitize_single_line_preview, scoped_flow_count, short_target_leaf,
    strip_workspace_prefixes, theater_pill_btn, CachedTermRow, CommandStreamTab, DockOutput,
    DockSize, FlowCountsCache, FlowKindFilter, FlowRelaysCache, StreamMonitorState, TermRowsCache,
    CORAL, INDIGO_AGREEMENT,
};
use crate::desktop::{
    delta::{FileRevision, FileRevisionLedger},
    design, document,
    flow::{
        CommandRunSummary, FlowDetail, FlowRelay, FlowRelayKind, NextTurnReaction, RelayTarget,
    },
    theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Margin, Rect,
    RichText, Sense, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Normalize trailing `"..."`, `".."`, `".…"`, or `"..…"` truncation markers into a
/// single crisp typographic ellipsis (`…`) without disturbing path syntax (`../`).
fn normalize_ellipsis(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim_end();
    if let Some(stem) = trimmed.strip_suffix("...") {
        if !stem.ends_with(['/', '\\']) {
            let clean = stem.trim_end_matches(['.', '…', ' ']);
            if !clean.is_empty() {
                return Cow::Owned(format!("{clean}…"));
            }
        }
    } else if let Some(stem) = trimmed.strip_suffix("..") {
        if !stem.ends_with(['/', '\\']) {
            let clean = stem.trim_end_matches(['.', '…', ' ']);
            if !clean.is_empty() {
                return Cow::Owned(format!("{clean}…"));
            }
        }
    } else if let Some(stem) = trimmed.strip_suffix('…') {
        if stem.ends_with('.') || stem.ends_with('…') {
            let clean = stem.trim_end_matches(['.', '…', ' ']);
            if !clean.is_empty() {
                return Cow::Owned(format!("{clean}…"));
            }
        }
    }
    Cow::Borrowed(text)
}

pub(super) fn work_status_tone(status: &str, p: theme::Palette) -> Color32 {
    let trimmed = status.trim();
    match trimmed {
        "ongoing" => return TEAL,
        "partial" => return p.amber,
        "blocked" => return CORAL,
        "individual_sufficient" => return p.accent,
        "shared_sufficient" => return theme::GREEN,
        _ => {}
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "ongoing" => TEAL,
        "partial" => p.amber,
        "blocked" => CORAL,
        "individual_sufficient" | "slice ready" => p.accent,
        "shared_sufficient" | "shared sufficient" | "shared ready" => theme::GREEN,
        _ if lower.contains("ready") || lower.contains("done") || lower.contains("complete") => {
            theme::GREEN
        }
        _ if lower.contains("wait") || lower.contains("pause") || lower.contains("hold") => p.amber,
        _ if lower.contains("block") || lower.contains("fail") || lower.contains("err") => CORAL,
        _ if lower.contains("work") || lower.contains("active") || lower.contains("run") => TEAL,
        _ => p.muted,
    }
}

pub(super) fn command_status_pill_spec(cmd: &CommandRunSummary, p: theme::Palette) -> (String, Color32) {
    if cmd.is_live {
        if cmd.live_state == "uncertain" {
            ("UNCERTAIN".to_owned(), CORAL)
        } else if cmd.live_state == "pending" {
            ("QUEUED".to_owned(), p.amber)
        } else {
            ("RUN".to_owned(), TEAL)
        }
    } else if cmd.timed_out {
        ("TIMEOUT".to_owned(), CORAL)
    } else if cmd.cancelled {
        ("CANCEL".to_owned(), CORAL)
    } else if cmd.success && !cmd.problem {
        match cmd.exit_code {
            Some(c) => (format!("✓ {c}"), theme::GREEN),
            None => ("✓ OK".to_owned(), theme::GREEN),
        }
    } else {
        match cmd.exit_code {
            Some(c) => (format!("✗ {c}"), CORAL),
            None => ("✗ ERR".to_owned(), CORAL),
        }
    }
}

pub(super) fn command_output_preview_line(
    cmd: &CommandRunSummary,
    root: &std::path::Path,
    well_fill: Color32,
    p: theme::Palette,
) -> (String, Color32) {
    let stderr = cmd.stderr_preview.trim();
    let stdout = cmd.stdout_preview.trim();
    if !stderr.is_empty() {
        let stripped = strip_workspace_prefixes(stderr, root);
        (
            meaningful_output_preview(&stripped, 120),
            p.ink_on(CORAL, well_fill),
        )
    } else if !stdout.is_empty() {
        let stripped = strip_workspace_prefixes(stdout, root);
        (meaningful_output_preview(&stripped, 120), p.muted)
    } else if !cmd.outputs.is_empty() {
        let n = cmd.outputs.len();
        (
            format!("→ {n} output {}", if n == 1 { "file" } else { "files" }),
            p.ink_on(TEAL, well_fill),
        )
    } else if cmd.is_live {
        if cmd.live_state == "uncertain" {
            (
                "Uncertain outcome — verify before retrying".to_owned(),
                p.ink_on(CORAL, well_fill),
            )
        } else {
            (
                format!("{} · {}", cmd.live_state, cmd.directory_mode),
                p.ink_on(TEAL, well_fill),
            )
        }
    } else if let Some(err) = cmd.error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let cleaned = sanitize_single_line_preview(&strip_workspace_prefixes(err, root));
        (clip(&cleaned, 96), p.ink_on(CORAL, well_fill))
    } else {
        ("(no output)".to_owned(), p.muted_subtle())
    }
}

fn actor_now_state(view: &View, actor: &str, work_id: &str) -> Option<NowState> {
    if actor.is_empty() {
        return None;
    }
    if !work_id.is_empty() {
        view.model.persona_in_work(actor, work_id).map(|pr| pr.state)
    } else {
        view.model
            .persona_for_scope(actor, view.scope_work)
            .map(|pr| pr.state)
    }
}

/// True when a line is empty or contains only structural braces/punctuation/dividers
/// (`{`, `}`, `},`, `[`, `]`, `---`, `===`, etc.).
fn is_boilerplate_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    t.chars().all(|c| {
        matches!(
            c,
            '{' | '}'
                | '['
                | ']'
                | '('
                | ')'
                | ','
                | ':'
                | ';'
                | '-'
                | '='
                | '_'
                | '*'
                | '~'
                | '#'
                | '|'
                | '+'
                | '/'
                | '\\'
                | '`'
                | '.'
                | ' '
                | '\t'
        )
    })
}

/// Parse a pretty-printed JSON line `"key": <val>` into `(key, value_without_trailing_comma)`.
fn parse_json_key_line(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('"')?;
    let mut escaped = false;
    let mut key_end = None;
    for (i, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            key_end = Some(i);
            break;
        }
    }
    let key_end = key_end?;
    let key = &rest[..key_end];
    if key.is_empty() {
        return None;
    }
    let after_key = rest[key_end + 1..].trim_start();
    let val = after_key
        .strip_prefix(':')?
        .trim()
        .trim_end_matches(',')
        .trim();
    Some((key, val))
}

/// True when `text` begins as multi-line pretty-printed JSON (`{\n  "key": ...` or `[\n ...`).
fn looks_like_pretty_json(text: &str) -> bool {
    let mut saw_opener = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if matches!(line, "{" | "[") {
            saw_opener = true;
            continue;
        }
        if is_boilerplate_line(line) {
            continue;
        }
        if parse_json_key_line(line).is_some() {
            return true;
        }
        return saw_opener && (line.starts_with('"') || line.starts_with('{'));
    }
    false
}

/// Extract a crisp, informative single-line preview from command stdout/stderr:
/// skips empty and pure brace/punctuation lines (`{`, `}`, `},`, `[`, `]`, `---`, `===`)
/// and, for pretty-printed JSON, joins 2–3 informative `"key": value` leaf lines
/// (e.g. `clearance: 74 · silk_over_copper: 1 · lib_footprint_issues: 199`).
pub(super) fn meaningful_output_preview(text: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(16);
    let has_box_or_gutter = text.contains(['╭', '╰', '│', '┌', '└', '─'])
        || text.contains("Traceback (most recent call last)");
    if has_box_or_gutter {
        let sanitized = sanitize_single_line_preview(text);
        if !sanitized.is_empty() {
            return clip(&sanitized, max_chars);
        }
    }
    if looks_like_pretty_json(text) {
        let mut primary_leaves: Vec<String> = Vec::new();
        let mut secondary_leaves: Vec<String> = Vec::new();
        for line in text.lines().map(str::trim) {
            if let Some((key, raw_val)) = parse_json_key_line(line) {
                if raw_val.is_empty() || matches!(raw_val, "{" | "[") {
                    continue;
                }
                let is_empty_val = matches!(raw_val, "{}" | "[]" | "\"\"" | "null");
                let clean_val = if let Some(inner) = raw_val.strip_prefix('"') {
                    inner.strip_suffix('"').unwrap_or(inner).trim()
                } else {
                    raw_val
                };
                if clean_val.is_empty() {
                    continue;
                }
                let entry = format!("{}: {}", clip(key, 32), clip(clean_val, 32));
                if is_empty_val {
                    if secondary_leaves.len() < 3 {
                        secondary_leaves.push(entry);
                    }
                } else {
                    primary_leaves.push(entry);
                    if primary_leaves.len() >= 3 {
                        break;
                    }
                }
            }
        }
        if !primary_leaves.is_empty() {
            return clip(&primary_leaves.join(" · "), max_chars);
        }
        if !secondary_leaves.is_empty() {
            return clip(&secondary_leaves.join(" · "), max_chars);
        }
        let mut scalars: Vec<String> = Vec::new();
        for line in text.lines().map(str::trim) {
            if is_boilerplate_line(line) {
                continue;
            }
            let cleaned = line.trim_end_matches(',').trim();
            let cleaned = cleaned
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(cleaned)
                .trim();
            if !cleaned.is_empty() && !is_boilerplate_line(cleaned) {
                scalars.push(clip(cleaned, 36));
                if scalars.len() >= 3 {
                    break;
                }
            }
        }
        if !scalars.is_empty() {
            return clip(&scalars.join(" · "), max_chars);
        }
    }

    if let Some(line) = text
        .lines()
        .map(str::trim)
        .find(|l| !is_boilerplate_line(l))
    {
        return clip(line, max_chars);
    }

    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| clip(l, max_chars))
        .unwrap_or_default()
}

/// Count how many complete wrapped rows in `galley` fit cleanly within `max_h` pixels.
fn whole_rows_fitting(galley: &egui::Galley, max_h: f32) -> usize {
    if max_h <= 0.0_f32 || galley.rows.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    for row in &galley.rows {
        if row.rect().max.y <= max_h + 0.25_f32 {
            count += 1;
        } else {
            break;
        }
    }
    count
}

pub(super) fn relay_badge_spec(relay: &FlowRelay, p: theme::Palette) -> (String, Color32) {
    if relay.kind == FlowRelayKind::Command {
        if let Some(cmd) = &relay.command {
            if cmd.is_live {
                return if cmd.live_state == "uncertain" {
                    ("UNCERTAIN".to_owned(), CORAL)
                } else if cmd.live_state == "pending" {
                    ("QUEUED".to_owned(), p.amber)
                } else {
                    ("RUN".to_owned(), TEAL)
                };
            }
            if cmd.timed_out {
                return ("TIMEOUT".to_owned(), CORAL);
            }
            if cmd.cancelled {
                return ("CANCEL".to_owned(), CORAL);
            }
            if cmd.success && !cmd.problem {
                return (format!("CMD ✓{}", cmd.exit_code.unwrap_or(0)), theme::GREEN);
            }
            return match cmd.exit_code {
                Some(c) => (format!("CMD ✗{c}"), CORAL),
                None => ("CMD ✗".to_owned(), CORAL),
            };
        }
        return if relay.problem {
            ("CMD ✗".to_owned(), CORAL)
        } else {
            ("CMD".to_owned(), theme::GREEN)
        };
    }
    let badge = relay.kind_badge.trim();
    let lower = badge.to_ascii_lowercase();
    match relay.kind {
        FlowRelayKind::Handoff => {
            let label = if badge.is_empty() {
                if relay.problem {
                    "HANDOFF ✗".to_owned()
                } else {
                    "HANDOFF".to_owned()
                }
            } else {
                badge.to_ascii_uppercase()
            };
            let tone = if relay.problem
                || matches!(label.as_str(), "DECLINED" | "WITHDRAWN" | "REJECTED")
                || label.contains('✗')
            {
                p.coral
            } else if matches!(label.as_str(), "JOINED" | "ACCEPTED" | "RESUMED")
                || label.contains('✓')
            {
                p.green
            } else if matches!(
                label.as_str(),
                "INVITE" | "INVITED" | "PROPOSAL" | "PROPOSED" | "AMENDED"
            ) {
                p.amber
            } else if matches!(label.as_str(), "HUMAN REQ" | "REQ PACKET") {
                p.accent
            } else {
                p.blue
            };
            (label, tone)
        }
        FlowRelayKind::Message => {
            let to_user = !relay.from_is_operator
                && matches!(relay.to, RelayTarget::User | RelayTarget::Operator(_));
            let label = if badge.is_empty() || lower == "message" {
                if to_user {
                    "NOTE".to_owned()
                } else {
                    "MSG".to_owned()
                }
            } else {
                badge.to_ascii_uppercase()
            };
            let tone = if relay.problem {
                p.coral
            } else if (to_user && lower != "feedback")
                || matches!(
                    lower.as_str(),
                    "reply" | "human" | "requester" | "req reply" | "human prog"
                )
            {
                p.accent
            } else if lower == "feedback" {
                p.amber
            } else {
                p.blue
            };
            (label, tone)
        }
        FlowRelayKind::FileHandoff => {
            let label = match lower.as_str() {
                "" => "FILE".to_owned(),
                "sharedinmessage" => "SHARED".to_owned(),
                "stagedforrun" => "STAGED".to_owned(),
                _ => badge.to_ascii_uppercase(),
            };
            let tone = if relay.problem { p.coral } else { p.amber };
            (label, tone)
        }
        FlowRelayKind::Delivery => {
            let label = if badge.is_empty() {
                "DELIVERY".to_owned()
            } else {
                badge.to_ascii_uppercase()
            };
            let tone = if relay.problem { p.coral } else { p.green };
            (label, tone)
        }
        FlowRelayKind::Review => {
            if badge.eq_ignore_ascii_case("inconclusive")
                || relay
                    .verdict
                    .as_deref()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("inconclusive"))
            {
                ("INCONCLUSIVE".to_owned(), p.amber)
            } else if lower.starts_with("check") {
                (
                    badge.to_ascii_uppercase(),
                    if relay.problem { p.coral } else { p.green },
                )
            } else if lower == "rejected" {
                ("REJECTED".to_owned(), p.coral)
            } else if lower == "accepted" {
                ("ACCEPTED".to_owned(), p.green)
            } else if lower.starts_with("req review") {
                (
                    badge.to_ascii_uppercase(),
                    if relay.problem { p.coral } else { p.green },
                )
            } else if relay.problem {
                ("CONCERN !".to_owned(), p.coral)
            } else if relay
                .verdict
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty())
                || badge.contains('✓')
                || lower == "supported"
            {
                ("REVIEW ✓".to_owned(), p.green)
            } else {
                ("REVIEW".to_owned(), p.green)
            }
        }
        FlowRelayKind::Agreement => {
            if matches!(lower.as_str(), "endorsed" | "endorse") {
                ("ENDORSED".to_owned(), p.green)
            } else if matches!(lower.as_str(), "dissented" | "dissent") {
                ("DISSENTED".to_owned(), p.coral)
            } else if matches!(lower.as_str(), "withdrew" | "withdraw" | "withdrawn") {
                ("WITHDREW".to_owned(), p.muted)
            } else if relay.problem {
                let label = if badge.is_empty() || lower == "agreement" {
                    "AGREE !".to_owned()
                } else {
                    badge.to_ascii_uppercase()
                };
                (label, p.coral)
            } else if lower == "proposal" {
                ("PROPOSAL".to_owned(), p.amber)
            } else if matches!(lower.as_str(), "proposed" | "agreement") {
                ("PROPOSED".to_owned(), p.amber)
            } else if !badge.is_empty() {
                (badge.to_ascii_uppercase(), INDIGO_AGREEMENT)
            } else {
                ("AGREE".to_owned(), INDIGO_AGREEMENT)
            }
        }
        FlowRelayKind::Command => ("CMD".to_owned(), p.green),
        FlowRelayKind::Workcell => {
            let lbl = match lower.as_str() {
                "consult" | "consultation" => "CONSULT".to_owned(),
                "" => "WORKCELL".to_owned(),
                _ => badge.to_ascii_uppercase(),
            };
            (lbl, if relay.problem { p.coral } else { p.teal })
        }
    }
}

fn relay_badge_tooltip(relay: &FlowRelay) -> Option<&'static str> {
    if relay.kind != FlowRelayKind::Message {
        return None;
    }
    let lower = relay.kind_badge.trim().to_ascii_lowercase();
    let to_user = !relay.from_is_operator
        && matches!(relay.to, RelayTarget::User | RelayTarget::Operator(_));
    if to_user {
        match lower.as_str() {
            "reply" => Some("Direct reply to you"),
            "req reply" => Some("Direct reply to your request"),
            "human prog" => Some("Progress update on your request"),
            "feedback" => Some("Feedback sent to you"),
            "" | "message" => Some("Direct note to you (sent via peer.message)"),
            _ => Some("Message addressed to you"),
        }
    } else if relay.from_is_operator || matches!(lower.as_str(), "human" | "requester") {
        Some("Message from you")
    } else if lower == "broadcast" {
        Some("Broadcast message to the room")
    } else if lower.is_empty() || lower == "message" {
        Some("Direct peer-to-peer message")
    } else {
        None
    }
}

fn paint_actor_avatar(
    ui: &Ui,
    view: &View,
    rect: Rect,
    actor: &str,
    is_operator: bool,
    p: theme::Palette,
    dark: bool,
) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    if !is_operator && !actor.is_empty() && view.model.persona(actor).is_some() {
        view.paint_sigil(ui, rect, actor);
    } else {
        let tone = actor_tone(view, actor, is_operator, p);
        let fill = widgets::dual_wash(p, dark, tone);
        let ink = p.ink_on(tone, fill);
        let painter = ui.painter();
        let rad = rect.width().min(rect.height()) * 0.46_f32;
        painter.circle_filled(rect.center(), rad, fill);
        painter.circle_stroke(
            rect.center(),
            rad,
            Stroke::new(0.85_f32, widgets::dual_border(p, dark, tone)),
        );
        let initial = actor_display_name(view, actor, is_operator)
            .chars()
            .next()
            .unwrap_or('Y')
            .to_ascii_uppercase()
            .to_string();
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            initial,
            FontId::proportional((rect.height() * 0.54_f32).clamp(10.0_f32, 12.0_f32)),
            ink,
        );
    }
}

/// Paint a crisp vector horizontal arrow using `egui::Painter` geometry.
#[allow(clippy::too_many_arguments)]
fn paint_vector_arrow(
    painter: &egui::Painter,
    x0: f32,
    x1: f32,
    cy: f32,
    color: Color32,
    stroke_w: f32,
    head_len: f32,
    head_half_h: f32,
) {
    if x1 <= x0 + head_len + 2.0_f32 {
        return;
    }
    let shaft_end = (x1 - head_len + 0.8_f32).max(x0);
    painter.line_segment(
        [pos2(x0, cy), pos2(shaft_end, cy)],
        Stroke::new(stroke_w, color),
    );
    painter.add(egui::Shape::convex_polygon(
        vec![
            pos2(x1, cy),
            pos2(x1 - head_len, cy - head_half_h),
            pos2(x1 - head_len, cy + head_half_h),
        ],
        color,
        Stroke::NONE,
    ));
}

/// Paint a crisp curved amber self-loop return arc using `egui::Painter` geometry.
fn paint_self_loop_arc(
    painter: &egui::Painter,
    x0: f32,
    x1: f32,
    cy: f32,
    color: Color32,
    stroke_w: f32,
) {
    let span = (x1 - x0).max(12.0_f32);
    let mid_x = (x0 + x1) * 0.5_f32;
    let arch_h = (span * 0.34_f32).clamp(4.5_f32, 9.5_f32);
    let steps = 8usize;
    let p0 = pos2(x0, cy + 1.5_f32);
    let p1 = pos2(mid_x, cy - arch_h);
    let p2 = pos2(x1 - 3.6_f32, cy + 1.0_f32);
    let mut pts = Vec::with_capacity(steps.saturating_add(1));
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let inv = 1.0_f32 - t;
        let x = inv * inv * p0.x + 2.0_f32 * inv * t * p1.x + t * t * p2.x;
        let y = inv * inv * p0.y + 2.0_f32 * inv * t * p1.y + t * t * p2.y;
        pts.push(pos2(x, y));
    }
    painter.add(egui::Shape::line(pts, Stroke::new(stroke_w, color)));
    painter.add(egui::Shape::convex_polygon(
        vec![
            pos2(x1, cy + 2.2_f32),
            pos2(x1 - 5.2_f32, cy - 1.5_f32),
            pos2(x1 - 3.8_f32, cy + 3.8_f32),
        ],
        color,
        Stroke::NONE,
    ));
}

fn relays_form_baton_chain(prev: &FlowRelay, next: &FlowRelay) -> bool {
    if prev.is_self_loop {
        !prev.from_actor.is_empty() && prev.from_actor == next.from_actor
    } else if let Some(peer) = prev.to.peer_id() {
        peer == next.from_actor
    } else {
        false
    }
}

fn is_openable_resource(reference: &str) -> bool {
    reference.starts_with("asset:")
        || reference.starts_with("object:")
        || reference.starts_with("delivery:")
        || reference.starts_with("outcome:")
}

fn target_compact_spec(view: &View, target: &RelayTarget, p: theme::Palette) -> (String, Color32) {
    match target {
        RelayTarget::Peer(pid) => (clip(view.model.label(pid), 14), view.color(pid)),
        RelayTarget::SelfLoop { turn, streak } => {
            let lbl = match (*turn > 0, *streak >= 2) {
                (true, true) => format!("Self T{turn} ×{streak}"),
                (true, false) => format!("Self T{turn}"),
                (false, true) => format!("Self ×{streak}"),
                (false, false) => "Self".to_owned(),
            };
            (lbl, p.amber)
        }
        RelayTarget::Team(_) => ("Room notice".to_owned(), p.blue),
        RelayTarget::User | RelayTarget::Operator(_) => ("You".to_owned(), p.accent),
        RelayTarget::Workcell(label) => (clip(label, 16), p.teal),
        RelayTarget::Runtime => ("Runtime".to_owned(), p.muted),
    }
}

fn collect_flow_persona_counts_cached(
    state: &mut StreamMonitorState,
    view: &View,
) -> Arc<Vec<(String, String, usize)>> {
    let flow_gen = view.flow.generation;
    let records_gen = view.model.records_generation;
    if let Some(cache) = state.flow_counts_cache.as_ref() {
        if cache.flow_gen == flow_gen
            && cache.records_gen == records_gen
            && cache.scope_work.as_deref() == view.scope_work
        {
            return Arc::clone(&cache.items);
        }
    }
    let items: Vec<(String, String, usize)> = match view.scope_work {
        None => view
            .flow
            .relay_indices_by_persona
            .iter()
            .filter(|(pid, idxs)| !pid.is_empty() && !idxs.is_empty())
            .map(|(pid, idxs)| (pid.clone(), view.model.label(pid).to_owned(), idxs.len()))
            .collect(),
        Some(wid) => {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for &idx in view.flow.work_relay_indices(wid) {
                if let Some(relay) = view.flow.relays.get(idx) {
                    if !relay.from_is_operator && !relay.from_actor.is_empty() {
                        *counts.entry(relay.from_actor.as_str()).or_insert(0) += 1;
                    }
                    if let Some(peer) = relay.to.peer_id() {
                        if !peer.is_empty() && peer != relay.from_actor {
                            *counts.entry(peer).or_insert(0) += 1;
                        }
                    }
                }
            }
            counts
                .into_iter()
                .map(|(pid, cnt)| (pid.to_owned(), view.model.label(pid).to_owned(), cnt))
                .collect()
        }
    };
    let shared = Arc::new(items);
    state.flow_counts_cache = Some(FlowCountsCache {
        flow_gen,
        records_gen,
        scope_work: view.scope_work.map(str::to_owned),
        items: Arc::clone(&shared),
    });
    shared
}

fn collect_filtered_flow_relay_indices_cached(
    state: &mut StreamMonitorState,
    view: &View<'_>,
) -> Arc<Vec<usize>> {
    let flow_gen = view.flow.generation;
    let persona_filter = state.persona_filter.as_deref();
    let kind_filter = state.flow_kind_filter;
    if let Some(cache) = state.flow_relays_cache.as_ref() {
        if cache.flow_gen == flow_gen
            && cache.scope_work.as_deref() == view.scope_work
            && cache.persona_filter.as_deref() == persona_filter
            && cache.kind_filter == kind_filter
        {
            return Arc::clone(&cache.indices);
        }
    }
    let all = view.flow.relays.as_slice();
    let matches_relay = |r: &FlowRelay| -> bool {
        let persona_ok = persona_filter.is_none_or(|pid| {
            r.from_actor == pid || r.to.peer_id() == Some(pid)
        });
        persona_ok && kind_filter.matches(r)
    };
    let indices: Vec<usize> = match (view.scope_work, persona_filter) {
        (Some(wid), _) => view
            .flow
            .work_relay_indices(wid)
            .iter()
            .copied()
            .filter(|&idx| all.get(idx).is_some_and(matches_relay))
            .collect(),
        (None, Some(pid)) => view
            .flow
            .persona_relay_indices(pid)
            .iter()
            .copied()
            .filter(|&idx| all.get(idx).is_some_and(|r| kind_filter.matches(r)))
            .collect(),
        (None, None) => all
            .iter()
            .enumerate()
            .filter_map(|(idx, r)| kind_filter.matches(r).then_some(idx))
            .collect(),
    };
    let shared = Arc::new(indices);
    state.flow_relays_cache = Some(FlowRelaysCache {
        flow_gen,
        scope_work: view.scope_work.map(str::to_owned),
        persona_filter: persona_filter.map(str::to_owned),
        kind_filter,
        indices: Arc::clone(&shared),
    });
    shared
}

const EXPANDED_TRI_STAGE_CARD_H: f32 = 138.0_f32;

#[allow(clippy::too_many_arguments)]
pub(super) fn show_mode_flow_and_outputs(
    ui: &mut Ui,
    in_central_panel: bool,
    view: &View,
    state: &mut StreamMonitorState,
    ledger: &FileRevisionLedger,
    focus: &mut Focus,
    actions: &mut Actions,
    output: &mut DockOutput,
    p: theme::Palette,
    dark: bool,
) {
    let scoped_total = scoped_flow_count(view);
    let flow_persona_items = collect_flow_persona_counts_cached(state, view);
    let compact_flow_bar = ui.available_width() < 780.0_f32;

    // Filter bar (strictly 20px fixed horizontal strip — zero vertical inflation)
    let mut next_kind: Option<FlowKindFilter> = None;
    let mut next_persona: Option<Option<String>> = None;
    let mut load_older = false;
    egui::ScrollArea::horizontal()
        .id_salt("stage-flow-filter-bar")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_min_height(20.0_f32);
                ui.set_max_height(20.0_f32);
                ui.spacing_mut().item_spacing.x = if compact_flow_bar { 4.0_f32 } else { 5.0_f32 };
                ui.add_space(2.0_f32);

                for kind in FlowKindFilter::ALL {
                    let active = state.flow_kind_filter == kind;
                    let tone = match kind {
                        FlowKindFilter::All => p.accent,
                        FlowKindFilter::Dialogue => p.blue,
                        FlowKindFilter::Invites => p.amber,
                        FlowKindFilter::CraftAndOps => TEAL,
                        FlowKindFilter::Deliveries => theme::GREEN,
                        FlowKindFilter::Compass => p.purple,
                    };
                    let lbl = if compact_flow_bar {
                        kind.short_label()
                    } else {
                        kind.label()
                    };
                    if paint_filter_chip(ui, lbl, active, tone, None, p, dark)
                        .on_hover_text(kind.label())
                        .clicked()
                    {
                        next_kind = Some(kind);
                    }
                }

                if !flow_persona_items.is_empty() {
                    let (sep_r, _) =
                        ui.allocate_exact_size(vec2(9.0_f32, 14.0_f32), Sense::hover());
                    ui.painter().line_segment(
                        [
                            pos2(sep_r.center().x, sep_r.top()),
                            pos2(sep_r.center().x, sep_r.bottom()),
                        ],
                        Stroke::new(1.0_f32, p.border),
                    );
                    if let Some(pick) = paint_persona_filter_chips(
                        ui,
                        view,
                        state.persona_filter.as_deref(),
                        scoped_total,
                        flow_persona_items.as_slice(),
                        compact_flow_bar,
                        false,
                        p,
                        dark,
                    ) {
                        next_persona = Some(pick);
                    }
                }

                if view.flow.has_older {
                    let (sep_r, _) =
                        ui.allocate_exact_size(vec2(9.0_f32, 14.0_f32), Sense::hover());
                    ui.painter().line_segment(
                        [
                            pos2(sep_r.center().x, sep_r.top()),
                            pos2(sep_r.center().x, sep_r.bottom()),
                        ],
                        Stroke::new(1.0_f32, p.border),
                    );
                    if paint_filter_chip(ui, "Load older", false, p.muted, None, p, dark)
                        .on_hover_text("Load older commands, responses, and handoffs")
                        .clicked()
                    {
                        load_older = true;
                    }
                }
            });
        });

    if let Some(k) = next_kind {
        state.flow_kind_filter = k;
        state.last_scrolled_flow_id = None;
    }
    if let Some(pf) = next_persona {
        state.persona_filter = pf;
        state.last_scrolled_flow_id = None;
    }
    if load_older {
        actions.push(Action::LoadOlderFlow);
    }

    ui.add_space(4.0_f32);

    if scoped_total == 0 {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(
                    "No command runs, turn responses, or inter-persona handoffs recorded in this scope yet.",
                )
                .size(12.0_f32)
                .color(p.muted),
            );
            if view.flow.has_older
                && theater_pill_btn(ui, "Load older", true, p.blue, p, dark).clicked()
            {
                actions.push(Action::LoadOlderFlow);
            }
        });
        return;
    }

    let filtered_indices = collect_filtered_flow_relay_indices_cached(state, view);
    let all_relays = view.flow.relays.as_slice();
    let filtered: Vec<&FlowRelay> = filtered_indices
        .iter()
        .filter_map(|&idx| all_relays.get(idx))
        .collect();
    if filtered.is_empty() {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("No flow relays match the current filter.")
                    .size(12.0_f32)
                    .color(p.muted),
            );
            if theater_pill_btn(ui, "Reset filters", true, p.blue, p, dark).clicked() {
                state.flow_kind_filter = FlowKindFilter::All;
                state.persona_filter = None;
            }
        });
        return;
    }

    let total = filtered.len();
    let newest_first = state.flow_newest_first;
    let active_flow_id = if state.flow_follow_live {
        filtered.last().map(|r| r.id)
    } else {
        state
            .selected_flow_id
            .filter(|&id| filtered.iter().any(|r| r.id == id))
            .or_else(|| filtered.last().map(|r| r.id))
    };
    if state.selected_flow_id.is_none() || state.flow_follow_live {
        state.selected_flow_id = active_flow_id;
    }

    if !in_central_panel {
        show_flow_docked_ribbon(
            ui,
            view,
            state,
            &filtered,
            active_flow_id,
            newest_first,
            focus,
            p,
            dark,
        );
        return;
    }

    // Posture B: Expanded In-Place Full-Stage Visual Signal-Flow Relay Diagram + Full Atelier Turn Inspector
    let total_avail_h = ui.available_height().max(380.0_f32);
    let avail_w = ui.available_width().max(260.0_f32);
    let diagram_h = (EXPANDED_TRI_STAGE_CARD_H + 26.0_f32)
        .clamp(158.0_f32, 174.0_f32)
        .min((total_avail_h - 210.0_f32).max(152.0_f32));

    show_flow_expanded_diagram(
        ui,
        view,
        state,
        &filtered,
        active_flow_id,
        newest_first,
        avail_w,
        diagram_h,
        focus,
        p,
        dark,
    );

    // Hairline divider between Top Diagram Canvas and Bottom Inspector
    let (div_r, _) = ui.allocate_exact_size(vec2(avail_w, 6.0_f32), Sense::hover());
    ui.painter().line_segment(
        [
            pos2(div_r.left(), div_r.center().y),
            pos2(div_r.right(), div_r.center().y),
        ],
        Stroke::new(1.0_f32, p.border),
    );

    let effective_id = state
        .selected_flow_id
        .or(active_flow_id)
        .filter(|&id| filtered.iter().any(|r| r.id == id))
        .or_else(|| filtered.last().map(|r| r.id));

    let Some(chrono_pos) = effective_id.and_then(|id| filtered.iter().position(|r| r.id == id))
    else {
        return;
    };

    let inspector_h = (ui.available_height()).max(200.0_f32);
    show_flow_expanded_inspector(
        ui,
        view,
        state,
        ledger,
        &filtered,
        chrono_pos,
        total,
        avail_w,
        inspector_h,
        focus,
        actions,
        output,
        p,
        dark,
    );
}

#[allow(clippy::too_many_arguments)]
fn show_flow_docked_ribbon(
    ui: &mut Ui,
    view: &View,
    state: &mut StreamMonitorState,
    filtered: &[&FlowRelay],
    active_flow_id: Option<u64>,
    newest_first: bool,
    focus: &mut Focus,
    p: theme::Palette,
    dark: bool,
) {
    let total = filtered.len();
    if total == 0 {
        return;
    }
    let avail_w = ui.available_width().max(1.0_f32);
    let avail_h = ui.available_height().max(1.0_f32);
    let rail_h = 19.0_f32;
    let rail_gap = 3.0_f32;
    let card_h = (avail_h - rail_h - rail_gap - 4.0_f32)
        .max(72.0_f32)
        .min((avail_h - rail_h - rail_gap).max(1.0_f32));
    let slot_h = (rail_h + rail_gap + card_h).min(avail_h);
    let min_card_w = 264.0_f32;
    let max_card_w = 360.0_f32;
    let gap = 16.0_f32;
    let edge_pad_x = 4.0_f32;
    let stepper_gap = 8.0_f32;
    let compact_rails = avail_w < 480.0_f32;
    let left_btn_w = measure_edge_stepper_rail_w(ui, total, true, compact_rails);
    let right_btn_w = measure_edge_stepper_rail_w(ui, total, false, compact_rails);
    let left_rail_w = left_btn_w + stepper_gap;
    let right_rail_w = right_btn_w + stepper_gap;

    let display_index_of = |chrono_idx: usize| -> usize {
        if newest_first {
            total.saturating_sub(1).saturating_sub(chrono_idx)
        } else {
            chrono_idx
        }
    };
    let chrono_index_of = |disp_idx: usize| -> usize {
        if newest_first {
            total.saturating_sub(1).saturating_sub(disp_idx)
        } else {
            disp_idx
        }
    };

    let win_id = egui::Id::new((
        "stage-flow-docked-window-start",
        state.persona_filter.as_deref(),
        state.flow_kind_filter as u8,
        newest_first,
    ));
    let saved_start = ui.ctx().data(|d| d.get_temp::<usize>(win_id).unwrap_or(0));

    let solve = |desired_start: usize, anchor_to_end: bool| {
        solve_whole_card_window(WholeCardWindowSpec {
            total,
            avail_w,
            desired_start,
            anchor_to_end,
            min_card_w,
            max_card_w,
            gap,
            edge_pad_x,
            left_rail_w,
            right_rail_w,
        })
    };

    let mut desired_start = saved_start;
    let mut anchor_to_end = false;
    let selection_changed =
        state.last_scrolled_flow_id != active_flow_id || state.last_flow_expanded;
    let mut ensure_sel_disp: Option<usize> = None;

    if state.flow_follow_live {
        if newest_first {
            desired_start = 0;
        } else {
            anchor_to_end = true;
        }
        state.last_scrolled_flow_id = active_flow_id;
        state.last_flow_expanded = false;
    } else if selection_changed {
        state.last_scrolled_flow_id = active_flow_id;
        state.last_flow_expanded = false;
        if let Some(sel_disp) = active_flow_id
            .and_then(|id| filtered.iter().position(|r| r.id == id))
            .map(display_index_of)
        {
            ensure_sel_disp = Some(sel_disp);
            let prov = solve(saved_start, false);
            let in_view = sel_disp >= prov.start_idx
                && sel_disp < prov.start_idx.saturating_add(prov.visible_count);
            if !in_view {
                if sel_disp.saturating_add(1) >= total {
                    anchor_to_end = true;
                } else if sel_disp < prov.start_idx {
                    desired_start = sel_disp;
                } else {
                    desired_start = sel_disp
                        .saturating_add(1)
                        .saturating_sub(prov.visible_count.max(1));
                }
            }
        }
    }

    let mut win = solve(desired_start, anchor_to_end);
    if let Some(sel_disp) = ensure_sel_disp {
        let vis_end = win.start_idx.saturating_add(win.visible_count);
        if sel_disp >= vis_end {
            win = solve(sel_disp, sel_disp.saturating_add(1) >= total);
        } else if sel_disp < win.start_idx {
            win = solve(sel_disp, false);
        }
    }

    let (ribbon_rect, _) = ui.allocate_exact_size(vec2(avail_w, slot_h), Sense::hover());
    let card_top_y = ribbon_rect.top() + rail_h + rail_gap;
    let cards_left = ribbon_rect.left() + edge_pad_x + win.left_rail_reserved;
    let card_w = win.card_w;
    let stride = card_w + gap;

    let mut next_start: Option<usize> = (win.start_idx != saved_start).then_some(win.start_idx);
    let mut manual_nav = false;
    let mut picked: Option<(u64, String, bool, bool)> = None;

    // Dedicated non-overlapping left overflow rail (`‹ +N`)
    if win.hidden_left > 0 {
        let left_rect = Rect::from_min_size(
            pos2(ribbon_rect.left() + edge_pad_x, card_top_y),
            vec2(left_btn_w, card_h),
        );
        if paint_edge_stepper_rail(
            ui,
            left_rect,
            true,
            win.hidden_left,
            compact_rails,
            p.blue,
            win_id.with("left-rail"),
            &format!("Show earlier relays ({} hidden on left)", win.hidden_left),
            p,
            dark,
        ) {
            next_start = Some(win.start_idx.saturating_sub(win.visible_count.max(1)));
            manual_nav = true;
        }
    }

    // Render ONLY whole cards that fit 100% unclipped inside the remaining width
    for slot_i in 0..win.visible_count {
        let disp_idx = win.start_idx.saturating_add(slot_i);
        if disp_idx >= total {
            break;
        }
        let chrono_idx = chrono_index_of(disp_idx);
        let relay = filtered[chrono_idx];
        let step_no = chrono_idx.saturating_add(1);
        let is_selected = active_flow_id == Some(relay.id);
        let from_hue = actor_tone(view, &relay.from_actor, relay.from_is_operator, p);
        let slot_x = cards_left + (slot_i as f32) * stride;

        // Top 19px sequence connector rail
        let rail_rect = Rect::from_min_size(pos2(slot_x, ribbon_rect.top()), vec2(card_w, rail_h));
        {
            let painter = ui
                .painter()
                .with_clip_rect(ui.clip_rect().intersect(ribbon_rect));
            let cy = rail_rect.center().y;
            let dot_c = pos2(rail_rect.left() + 5.0_f32, cy);
            let dot_col = if is_selected {
                p.ink(from_hue)
            } else {
                p.ink(from_hue).gamma_multiply(0.78_f32)
            };
            if is_selected {
                painter.circle_filled(dot_c, 4.4_f32, dot_col.gamma_multiply(0.24_f32));
            }
            painter.circle_filled(dot_c, if is_selected { 2.8_f32 } else { 2.2_f32 }, dot_col);
            let label_txt = if relay.created > 0 {
                format!("#{step_no} · {}", clock(relay.created))
            } else {
                format!("#{step_no}")
            };
            let lbl_col = if is_selected { p.text } else { p.muted };
            let g = painter.layout_no_wrap(label_txt, FontId::monospace(10.0_f32), lbl_col);
            let gsz = g.size();
            let txt_x = dot_c.x + 6.5_f32;
            painter.galley(pos2(txt_x, cy - gsz.y * 0.5_f32), g, lbl_col);

            let has_next_visible = slot_i.saturating_add(1) < win.visible_count
                && disp_idx.saturating_add(1) < total;
            if has_next_visible {
                let next_relay = filtered[chrono_index_of(disp_idx.saturating_add(1))];
                let chained = if newest_first {
                    relays_form_baton_chain(next_relay, relay)
                } else {
                    relays_form_baton_chain(relay, next_relay)
                };
                let x0 = txt_x + gsz.x + 7.0_f32;
                let x1 = rail_rect.right() + gap - 1.5_f32;
                if chained {
                    paint_vector_arrow(
                        &painter,
                        x0,
                        x1,
                        cy,
                        p.ink(from_hue),
                        1.6_f32,
                        5.2_f32,
                        2.8_f32,
                    );
                } else if x1 > x0 + 2.0_f32 {
                    painter.line_segment(
                        [pos2(x0, cy), pos2(x1, cy)],
                        Stroke::new(0.9_f32, p.hairline),
                    );
                }
            } else if disp_idx.saturating_add(1) < total {
                let x0 = txt_x + gsz.x + 7.0_f32;
                let x1 = rail_rect.right() - 2.0_f32;
                if x1 > x0 + 6.0_f32 {
                    painter.line_segment(
                        [pos2(x0, cy), pos2(x1, cy)],
                        Stroke::new(0.9_f32, p.hairline),
                    );
                }
            }
        }

        // Visual Relay Card (`card_w × card_h`)
        let card_rect = Rect::from_min_size(pos2(slot_x, card_top_y), vec2(card_w, card_h));
        let mut card_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("flow-docked-card", relay.id))
                .max_rect(card_rect)
                .layout(egui::Layout::top_down(Align::Min)),
        );
        let (clicked, inspect_expand) = paint_docked_flow_relay_card(
            &mut card_ui,
            view,
            relay,
            is_selected,
            card_w,
            card_h,
            p,
            dark,
        );
        if inspect_expand {
            picked = Some((relay.id, relay.from_actor.clone(), relay.from_is_operator, true));
        } else if clicked {
            picked = Some((relay.id, relay.from_actor.clone(), relay.from_is_operator, false));
        }
    }

    // Dedicated non-overlapping right overflow rail (`+N more ›`)
    if win.hidden_right > 0 {
        let right_rect = Rect::from_min_size(
            pos2(ribbon_rect.right() - edge_pad_x - right_btn_w, card_top_y),
            vec2(right_btn_w, card_h),
        );
        if paint_edge_stepper_rail(
            ui,
            right_rect,
            false,
            win.hidden_right,
            compact_rails,
            p.blue,
            win_id.with("right-rail"),
            &format!("Show more relays ({} more on right)", win.hidden_right),
            p,
            dark,
        ) {
            next_start = Some(win.start_idx.saturating_add(win.visible_count.max(1)));
            manual_nav = true;
        }
    }

    let wheel_step = consume_hwheel_card_step(
        ui,
        ribbon_rect,
        win_id.with("wheel"),
        win.hidden_left > 0,
        win.hidden_right > 0,
    );
    if wheel_step > 0 {
        next_start = Some(win.start_idx.saturating_add(wheel_step as usize));
        manual_nav = true;
    } else if wheel_step < 0 {
        next_start = Some(win.start_idx.saturating_sub(wheel_step.unsigned_abs()));
        manual_nav = true;
    }

    if manual_nav {
        state.flow_follow_live = false;
    }
    if let Some(ns) = next_start {
        ui.ctx().data_mut(|d| d.insert_temp(win_id, ns));
        if manual_nav && ns != win.start_idx {
            ui.ctx().request_repaint();
        }
    }

    if let Some((rid, actor, is_op, expand)) = picked {
        state.selected_flow_id = Some(rid);
        state.flow_follow_live = false;
        if !is_op && !actor.is_empty() && view.model.persona(&actor).is_some() {
            *focus = Focus::Persona(actor);
        }
        if expand {
            state.set_size(DockSize::Expanded);
            state.last_scrolled_flow_id = None;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_docked_flow_relay_card(
    ui: &mut Ui,
    view: &View,
    relay: &FlowRelay,
    selected: bool,
    card_w: f32,
    card_h: f32,
    p: theme::Palette,
    dark: bool,
) -> (bool, bool) {
    let from_hue = actor_tone(view, &relay.from_actor, relay.from_is_operator, p);
    let is_uncertain_cmd = relay
        .command
        .as_ref()
        .is_some_and(|c| c.is_live && c.live_state == "uncertain");
    let is_live_cmd = relay.command.as_ref().is_some_and(|c| c.is_live) && !is_uncertain_cmd;
    let card_tone = if relay.problem || is_uncertain_cmd {
        CORAL
    } else if is_live_cmd {
        TEAL
    } else if selected {
        p.blue
    } else {
        from_hue
    };
    let fill = if selected {
        p.panel
            .lerp_to_gamma(card_tone, if dark { 0.13_f32 } else { 0.07_f32 })
    } else if relay.problem || is_uncertain_cmd {
        p.panel
            .lerp_to_gamma(CORAL, if dark { 0.06_f32 } else { 0.035_f32 })
    } else if is_live_cmd {
        p.panel
            .lerp_to_gamma(TEAL, if dark { 0.06_f32 } else { 0.035_f32 })
    } else {
        p.panel
    };
    let border_col = if selected {
        p.ink_on(card_tone, fill)
    } else if relay.problem || is_uncertain_cmd {
        p.border_for(CORAL)
    } else if is_live_cmd {
        p.border_for(TEAL)
    } else {
        p.border
    };
    let stroke_w = if selected { 1.35_f32 } else { 0.85_f32 };
    let margin = Margin::symmetric(9, 6);
    let inner_w = (card_w - f32::from(margin.left + margin.right) - stroke_w * 2.0_f32).max(120.0_f32);
    let inner_h = (card_h - f32::from(margin.top + margin.bottom) - stroke_w * 2.0_f32).max(40.0_f32);
    let hdr_h = 22.0_f32;
    let foot_h = 17.0_f32;
    let gap_y = 4.0_f32;
    let show_footer = inner_h >= hdr_h + foot_h + gap_y * 2.0_f32 + 24.0_f32;
    let well_h = (inner_h - hdr_h - gap_y - if show_footer { foot_h + gap_y } else { 0.0_f32 })
        .max(18.0_f32);

    let card_hit_rect = Rect::from_min_size(ui.cursor().min, vec2(card_w, card_h));
    let card_resp = ui
        .interact(
            card_hit_rect,
            ui.id().with(("flow-docked-card-click", relay.id)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);

    let mut inspect_clicked = false;
    let frame_resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(stroke_w, border_col))
        .corner_radius(CornerRadius::same(9))
        .shadow(p.shadow())
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height(inner_h);
            ui.set_max_height(inner_h);
            ui.spacing_mut().item_spacing.y = gap_y;

            // Header (22px): [16px From] From ──▶ [16px To] To (or ↻ Self) | Semantic Badge
            egui::Sides::new()
                .height(hdr_h)
                .spacing(4.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        let (fr, _) =
                            ui.allocate_exact_size(vec2(16.0_f32, 16.0_f32), Sense::hover());
                        paint_actor_avatar(
                            ui,
                            view,
                            fr,
                            &relay.from_actor,
                            relay.from_is_operator,
                            p,
                            dark,
                        );
                        let from_name = clip(
                            &actor_display_name(view, &relay.from_actor, relay.from_is_operator),
                            11,
                        );
                        ui.add(
                            egui::Label::new(design::semibold(from_name, 11.0_f32).color(p.text))
                                .extend()
                                .selectable(false),
                        );

                        // Painted vector arrow / curved self-loop arc
                        let (ar, _) =
                            ui.allocate_exact_size(vec2(18.0_f32, 14.0_f32), Sense::hover());
                        if relay.is_self_loop {
                            paint_self_loop_arc(
                                ui.painter(),
                                ar.left() + 1.0_f32,
                                ar.right() - 1.0_f32,
                                ar.center().y,
                                p.ink(p.amber),
                                1.35_f32,
                            );
                        } else {
                            paint_vector_arrow(
                                ui.painter(),
                                ar.left() + 1.0_f32,
                                ar.right() - 1.0_f32,
                                ar.center().y,
                                p.ink(from_hue).gamma_multiply(0.85_f32),
                                1.25_f32,
                                4.5_f32,
                                2.5_f32,
                            );
                        }

                        match &relay.to {
                            RelayTarget::Peer(pid) => {
                                let (tr, _) = ui.allocate_exact_size(
                                    vec2(16.0_f32, 16.0_f32),
                                    Sense::hover(),
                                );
                                paint_actor_avatar(ui, view, tr, pid, false, p, dark);
                                let to_hue = view.color(pid);
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(clip(view.model.label(pid), 11), 11.0_f32)
                                            .color(p.ink_on(to_hue, fill)),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            }
                            other => {
                                let (lbl, tone) = target_compact_spec(view, other, p);
                                paint_micro_tag(ui, &lbl, tone, 10.0_f32, p, dark);
                            }
                        }
                    },
                    |ui| {
                        let (badge_txt, badge_tone) = relay_badge_spec(relay, p);
                        paint_micro_tag_with_tip(
                            ui,
                            &badge_txt,
                            badge_tone,
                            10.0_f32,
                            relay_badge_tooltip(relay),
                            p,
                            dark,
                        );
                    },
                );

            // Payload Well (flex, recessed, clipped strictly to exact height)
            paint_flow_payload_well(
                ui,
                view,
                relay,
                PayloadWellSpec {
                    width: inner_w,
                    height: well_h,
                    expanded_card: false,
                },
                p,
                dark,
            );

            // Footer (17px): bytes / elapsed / file | Inspect ↗
            if show_footer {
                egui::Sides::new()
                    .height(foot_h)
                    .spacing(4.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            let meta = flow_card_footer_meta(view, relay);
                            let clean_meta = normalize_ellipsis(&meta);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(clean_meta.as_ref())
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        },
                        |ui| {
                            let btn = ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Inspect ↗")
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(if selected {
                                                p.ink_on(p.blue, fill)
                                            } else {
                                                p.muted
                                            }),
                                    )
                                    .small()
                                    .frame(false),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("Expand in-place Signal-Flow Diagram & Full Output Inspector");
                            if btn.clicked() {
                                inspect_clicked = true;
                            }
                        },
                    );
            }
        })
        .response;

    design::specimen_card_chrome(
        ui.painter(),
        frame_resp.rect,
        9.0_f32,
        (selected || is_live_cmd || relay.problem).then_some(card_tone),
        p,
        dark,
    );

    let expand = inspect_clicked || card_resp.double_clicked();
    let clicked = card_resp.clicked() && !inspect_clicked;
    (clicked, expand)
}

fn paint_micro_tag(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    font_size: f32,
    p: theme::Palette,
    dark: bool,
) {
    paint_micro_tag_with_tip(ui, label, tone, font_size, None, p, dark);
}

fn paint_micro_tag_with_tip(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    font_size: f32,
    tooltip: Option<&str>,
    p: theme::Palette,
    dark: bool,
) {
    let fill = widgets::dual_wash(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let g = WidgetText::from(design::mono_bold(label, font_size.max(10.0_f32)).color(ink))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let sz = g.size();
    let (r, resp) = ui.allocate_exact_size(
        vec2(sz.x.ceil() + 9.0_f32, (sz.y.ceil() + 3.5_f32).max(16.5_f32)),
        Sense::hover(),
    );
    if ui.is_rect_visible(r) {
        ui.painter().rect(
            r,
            CornerRadius::same(5),
            fill,
            Stroke::new(0.7_f32, widgets::dual_border(p, dark, tone)),
            StrokeKind::Inside,
        );
        ui.painter().galley(
            pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
            g,
            ink,
        );
    }
    if let Some(tip) = tooltip {
        resp.on_hover_text(tip);
    }
}

fn humanize_verdict_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "accepted" => "Accepted".to_owned(),
        "rejected" => "Rejected".to_owned(),
        "declined" => "Declined".to_owned(),
        "endorse" | "endorsed" => "Endorsed".to_owned(),
        "dissent" | "dissented" => "Dissented".to_owned(),
        "withdraw" | "withdrawn" => "Withdrawn".to_owned(),
        "supported" => "Supported".to_owned(),
        "concern" | "concerning" => "Concern".to_owned(),
        "inconclusive" => "Inconclusive".to_owned(),
        "needs_revision" => "Needs revision".to_owned(),
        "pass" => "Pass".to_owned(),
        "fail" => "Fail".to_owned(),
        _ => {
            let cleaned = trimmed.replace('_', " ");
            let mut chars = cleaned.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

fn flow_card_footer_meta(view: &View, relay: &FlowRelay) -> String {
    if let Some(cmd) = &relay.command {
        let mut parts = Vec::new();
        let total_b = cmd.stdout_bytes.saturating_add(cmd.stderr_bytes);
        if total_b > 0 {
            parts.push(format_bytes(total_b));
        }
        if let Some(ms) = cmd.elapsed_ms {
            parts.push(format_duration_ms(ms));
        }
        if !cmd.outputs.is_empty() {
            parts.push(format!(
                "{} {}",
                cmd.outputs.len(),
                if cmd.outputs.len() == 1 { "file" } else { "files" }
            ));
        }
        if !parts.is_empty() {
            return parts.join(" · ");
        }
        if !cmd.directory_mode.is_empty() {
            return cmd.directory_mode.clone();
        }
    }
    let mut parts = Vec::new();
    let verdict_label = relay
        .verdict
        .as_deref()
        .map(humanize_verdict_label)
        .filter(|s| !s.is_empty());
    let first_file_label = relay.file_paths.first().map(|first_file| {
        let leaf = elide_filename_middle_chars(short_target_leaf(first_file), 24);
        if relay.file_paths.len() > 1 {
            format!("{leaf} +{}", relay.file_paths.len().saturating_sub(1))
        } else {
            leaf
        }
    });
    match (verdict_label, first_file_label) {
        (Some(v), Some(f)) => {
            parts.push(clip(&v, 22));
            parts.push(f);
        }
        (Some(v), None) => {
            let v_clipped = clip(&v, 22);
            if !relay.work_id.is_empty() {
                if let Some(wt) = view
                    .model
                    .work(&relay.work_id)
                    .map(|w| w.title.trim())
                    .filter(|s| !s.is_empty())
                {
                    let wt_cap = 28usize
                        .saturating_sub(v_clipped.chars().count().saturating_add(3))
                        .clamp(12, 20);
                    parts.push(clip(wt, wt_cap));
                }
            }
            parts.push(v_clipped);
        }
        (None, Some(f)) => {
            parts.push(f);
        }
        (None, None) => {
            if !relay.work_id.is_empty() {
                parts.push(clip(view.model.work_title(&relay.work_id), 24));
            }
        }
    }
    if parts.is_empty() {
        if relay.kind == FlowRelayKind::Message
            && !relay.from_is_operator
            && matches!(relay.to, RelayTarget::User | RelayTarget::Operator(_))
            && (relay.kind_badge.is_empty() || relay.kind_badge.eq_ignore_ascii_case("message"))
        {
            "Direct note".to_owned()
        } else {
            relay.kind_badge.clone()
        }
    } else {
        parts.join(" · ")
    }
}

#[derive(Clone, Copy)]
struct PayloadWellSpec {
    width: f32,
    height: f32,
    expanded_card: bool,
}

/// Paint the recessed, strictly height-bounded payload well inside either a Docked
/// Relay Card or an Expanded Tri-Stage Signal-Flow Card.
fn paint_flow_payload_well(
    ui: &mut Ui,
    view: &View,
    relay: &FlowRelay,
    spec: PayloadWellSpec,
    p: theme::Palette,
    dark: bool,
) {
    let PayloadWellSpec {
        width: well_w,
        height: well_h,
        expanded_card,
    } = spec;
    let well_fill = p.field;
    let (rect, _) = ui.allocate_exact_size(vec2(well_w, well_h), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let base_clip = ui.clip_rect().intersect(rect);
    let painter = ui.painter().with_clip_rect(base_clip);
    let actor_state = actor_now_state(view, &relay.from_actor, &relay.work_id);
    painter.rect(
        rect,
        CornerRadius::same(6),
        well_fill,
        Stroke::new(0.75_f32, p.hairline),
        StrokeKind::Inside,
    );

    if relay.kind == FlowRelayKind::Command {
        if let Some(cmd) = &relay.command {
            let stripe_tone = if cmd.is_live {
                if cmd.live_state == "uncertain" {
                    CORAL
                } else if cmd.live_state == "pending" {
                    p.amber
                } else {
                    TEAL
                }
            } else if cmd.success && !cmd.problem {
                theme::GREEN
            } else {
                CORAL
            };
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(rect.left() + 1.5_f32, rect.top() + 3.0_f32),
                    pos2(rect.left() + 4.0_f32, rect.bottom() - 3.0_f32),
                ),
                CornerRadius::same(2),
                p.ink(stripe_tone),
            );

            let pad_l = rect.left() + 9.0_f32;
            let pad_r = rect.right() - 7.0_f32;
            let text_w = (pad_r - pad_l).max(40.0_f32);
            let mut y = rect.top() + 5.0_f32;

            // Optional right-side `[✓ 0 · 184ms]` badge inside Expanded Card payload capsule
            let (cmd_max_w, pill_h) = if expanded_card {
                let (st_txt, st_tone) = command_status_pill_spec(cmd, p);
                let pill_txt = match cmd.elapsed_ms {
                    Some(ms) => format!("{st_txt} · {}", format_duration_ms(ms)),
                    None => st_txt,
                };
                let pill_fill = widgets::dual_wash(p, dark, st_tone);
                let pill_ink = p.ink_on(st_tone, pill_fill);
                let pg = WidgetText::from(design::mono_bold(&pill_txt, 10.0_f32).color(pill_ink))
                    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let psz = pg.size();
                let pw = psz.x + 9.0_f32;
                let ph = (psz.y + 3.5_f32).max(16.0_f32);
                let pr = Rect::from_min_size(pos2(pad_r - pw, y - 1.0_f32), vec2(pw, ph));
                painter.rect(
                    pr,
                    CornerRadius::same(4),
                    pill_fill,
                    Stroke::new(0.7_f32, widgets::dual_border(p, dark, st_tone)),
                    StrokeKind::Inside,
                );
                painter.galley(
                    pos2(pr.center().x - psz.x * 0.5_f32, pr.center().y - psz.y * 0.5_f32),
                    pg,
                    pill_ink,
                );
                ((pr.left() - pad_l - 6.0_f32).max(40.0_f32), ph - 1.0_f32)
            } else {
                (text_w, 0.0_f32)
            };

            // Line 1: `$ <command_line>`
            let cmd_clean = strip_workspace_prefixes(&cmd.command_line, view.root);
            let cmd_g = WidgetText::from(
                design::mono_bold(format!("$ {cmd_clean}"), 10.0_f32).color(p.text),
            )
            .into_galley(ui, Some(TextWrapMode::Truncate), cmd_max_w, TextStyle::Small);
            let cmd_h = cmd_g.size().y;
            painter.galley(pos2(pad_l, y), cmd_g, p.text);
            y += cmd_h.max(pill_h) + 3.0_f32;

            // Reserve bottom 19px if `cmd.next_turn.is_some()` and well is tall enough
            let show_next_turn = cmd.next_turn.is_some() && well_h >= 58.0_f32;
            let body_bottom = if show_next_turn {
                rect.bottom() - 21.0_f32
            } else {
                rect.bottom() - 4.0_f32
            };

            // 2–3 lines of real stderr (coral) or stdout (muted)
            let use_stderr = !cmd.stderr_preview.trim().is_empty();
            let raw_stream = if use_stderr {
                cmd.stderr_preview.trim()
            } else {
                cmd.stdout_preview.trim()
            };
            let line_col = if use_stderr {
                p.ink_on(CORAL, well_fill)
            } else {
                p.muted
            };
            if !raw_stream.is_empty() {
                if looks_like_pretty_json(raw_stream) {
                    let preview = meaningful_output_preview(raw_stream, 180);
                    let preview_clean = normalize_ellipsis(&preview);
                    if !preview_clean.is_empty() && y + 11.0_f32 <= body_bottom {
                        let descender_pad = 3.0_f32;
                        let avail_body_h = (body_bottom - y).max(0.0_f32);
                        let mut job = egui::text::LayoutJob::simple(
                            preview_clean.into_owned(),
                            FontId::monospace(10.0_f32),
                            line_col,
                            text_w.max(1.0_f32),
                        );
                        job.wrap.overflow_character = Some('…');
                        let pg = ui.painter().layout_job(job.clone());
                        let fit_rows =
                            whole_rows_fitting(&pg, (avail_body_h - descender_pad).max(0.0_f32));
                        let visible_rows = if fit_rows > 0 {
                            fit_rows
                        } else if whole_rows_fitting(&pg, avail_body_h) > 0 {
                            1
                        } else {
                            0
                        };
                        if visible_rows > 0 {
                            let pg = if pg.rows.len() > visible_rows {
                                job.wrap.max_rows = visible_rows;
                                ui.painter().layout_job(job)
                            } else {
                                pg
                            };
                            let clip_max_y = if show_next_turn {
                                (y + pg.size().y + descender_pad).min(body_bottom)
                            } else {
                                (y + pg.size().y + descender_pad).min(rect.bottom() - 1.5_f32)
                            };
                            let clip_r = Rect::from_min_max(pos2(pad_l, y), pos2(pad_r, clip_max_y));
                            ui.painter()
                                .with_clip_rect(base_clip.intersect(clip_r))
                                .galley(pos2(pad_l, y), pg, line_col);
                        }
                    }
                } else if raw_stream.contains(['╭', '╰', '│', '┌', '└', '─'])
                    || raw_stream.contains("Traceback (most recent call last)")
                {
                    let cleaned = sanitize_single_line_preview(&strip_workspace_prefixes(
                        raw_stream, view.root,
                    ));
                    if !cleaned.is_empty() && y + 11.0_f32 <= body_bottom {
                        let lg = WidgetText::from(
                            RichText::new(&cleaned)
                                .monospace()
                                .size(10.0_f32)
                                .color(line_col),
                        )
                        .into_galley(ui, Some(TextWrapMode::Truncate), text_w, TextStyle::Small);
                        painter.galley(pos2(pad_l, y), lg, line_col);
                    }
                } else {
                    let mut shown = 0usize;
                    let max_lines = 3usize;
                    for line in raw_stream
                        .lines()
                        .map(str::trim)
                        .filter(|l| !is_boilerplate_line(l))
                    {
                        if shown >= max_lines || y + 11.0_f32 > body_bottom {
                            break;
                        }
                        let stripped = strip_workspace_prefixes(line, view.root);
                        let clean_line = normalize_ellipsis(&stripped);
                        let lg = WidgetText::from(
                            RichText::new(clean_line.as_ref())
                                .monospace()
                                .size(10.0_f32)
                                .color(line_col),
                        )
                        .into_galley(ui, Some(TextWrapMode::Truncate), text_w, TextStyle::Small);
                        let lh = lg.size().y;
                        let descender_clearance = if shown > 0 { 2.5_f32 } else { 0.0_f32 };
                        if y + lh + descender_clearance > body_bottom + 0.5_f32 {
                            break;
                        }
                        painter.galley(pos2(pad_l, y), lg, line_col);
                        y += lh + 1.5_f32;
                        shown = shown.saturating_add(1);
                    }
                    if shown == 0 && y + 11.0_f32 <= body_bottom {
                        let stripped = strip_workspace_prefixes(raw_stream, view.root);
                        let preview = meaningful_output_preview(&stripped, 120);
                        let clean_preview = normalize_ellipsis(&preview);
                        if !clean_preview.is_empty() {
                            let lg = WidgetText::from(
                                RichText::new(clean_preview.as_ref())
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(line_col),
                            )
                            .into_galley(ui, Some(TextWrapMode::Truncate), text_w, TextStyle::Small);
                            painter.galley(pos2(pad_l, y), lg, line_col);
                        }
                    }
                }
            } else if y + 11.0_f32 <= body_bottom {
                let (fallback_txt, fallback_col) =
                    command_output_preview_line(cmd, view.root, well_fill, p);
                let clean_fallback = normalize_ellipsis(&fallback_txt);
                let fg = WidgetText::from(
                    RichText::new(clean_fallback.as_ref())
                        .monospace()
                        .size(10.0_f32)
                        .color(fallback_col),
                )
                .into_galley(ui, Some(TextWrapMode::Truncate), text_w, TextStyle::Small);
                painter.galley(pos2(pad_l, y), fg, fallback_col);
            }

            // Crisp amber 1-line `↻ Next turn: <work_reason>` footer
            if show_next_turn {
                if let Some(nt) = &cmd.next_turn {
                    let foot_r = Rect::from_min_max(
                        pos2(rect.left() + 5.0_f32, rect.bottom() - 20.0_f32),
                        pos2(rect.right() - 4.0_f32, rect.bottom() - 2.0_f32),
                    );
                    let nt_fill = widgets::dual_wash(p, dark, p.amber);
                    let nt_ink = p.ink_on(p.amber, nt_fill);
                    painter.rect_filled(foot_r, CornerRadius::same(4), nt_fill);
                    let reason = if !nt.work_reason.trim().is_empty() {
                        nt.work_reason.trim()
                    } else if !nt.continuation_detail.trim().is_empty() {
                        nt.continuation_detail.trim()
                    } else {
                        resolve_work_status_chip(&nt.work_status, actor_state, p)
                            .map_or("", |(lbl, _)| lbl)
                    };
                    let excerpt = document::excerpt(reason, 90);
                    let nt_txt = format!("↻ Next turn: {}", normalize_ellipsis(&excerpt));
                    let ng = WidgetText::from(design::mono_bold(&nt_txt, 10.0_f32).color(nt_ink))
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Truncate),
                            (foot_r.width() - 8.0_f32).max(32.0_f32),
                            TextStyle::Small,
                        );
                    let nsz = ng.size();
                    painter.galley(
                        pos2(foot_r.left() + 4.0_f32, foot_r.center().y - nsz.y * 0.5_f32),
                        ng,
                        nt_ink,
                    );
                }
            }
            return;
        }
    }

    let pad_l = rect.left() + 8.0_f32;
    let pad_r = rect.right() - 7.0_f32;
    let text_w = (pad_r - pad_l).max(40.0_f32);
    let mut y = rect.top() + 5.0_f32;

    if relay.kind == FlowRelayKind::FileHandoff {
        let primary_path = relay
            .file_paths
            .first()
            .map(String::as_str)
            .unwrap_or(relay.headline.as_str());
        let (fmt_tag, fmt_col) = widgets::format_pill(primary_path);
        let tag_fill = widgets::dual_wash(p, dark, fmt_col);
        let tag_ink = p.ink_on(fmt_col, tag_fill);
        let tg = WidgetText::from(design::mono_bold(fmt_tag, 10.0_f32).color(tag_ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let tsz = tg.size();
        let tw = tsz.x + 9.0_f32;
        let th = (tsz.y + 3.5_f32).max(16.5_f32);
        let tr = Rect::from_min_size(pos2(pad_l, y), vec2(tw, th));
        painter.rect(
            tr,
            CornerRadius::same(4),
            tag_fill,
            Stroke::new(0.7_f32, widgets::dual_border(p, dark, fmt_col)),
            StrokeKind::Inside,
        );
        painter.galley(
            pos2(tr.center().x - tsz.x * 0.5_f32, tr.center().y - tsz.y * 0.5_f32),
            tg,
            tag_ink,
        );

        let name_x = tr.right() + 5.0_f32;
        let action_txt = relay.kind_badge.trim();
        let ag = WidgetText::from(
            RichText::new(action_txt)
                .monospace()
                .size(10.0_f32)
                .color(p.ink_on(p.amber, well_fill)),
        )
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let asz = ag.size();
        let act_x = (pad_r - asz.x).max(name_x + 24.0_f32);
        painter.galley(
            pos2(act_x, tr.center().y - asz.y * 0.5_f32),
            ag,
            p.ink_on(p.amber, well_fill),
        );

        let leaf = short_target_leaf(primary_path);
        let leaf_max_w = (act_x - name_x - 5.0_f32).max(24.0_f32);
        let fitted_leaf = theme::elide_filename_to_width(ui, leaf, leaf_max_w, |s| {
            design::semibold(s, 10.5_f32).color(p.text)
        });
        let ng = WidgetText::from(design::semibold(fitted_leaf.as_ref(), 10.5_f32).color(p.text))
            .into_galley(
                ui,
                Some(TextWrapMode::Truncate),
                leaf_max_w,
                TextStyle::Small,
            );
        painter.galley(
            pos2(name_x, tr.center().y - ng.size().y * 0.5_f32),
            ng,
            p.text,
        );
        y += th + 4.0_f32;

        let sub_raw = if !relay.body_preview.trim().is_empty() {
            relay.body_preview.trim()
        } else {
            relay.headline.trim()
        };
        let sub_clean = normalize_ellipsis(sub_raw);
        if !sub_clean.is_empty() && y + 11.0_f32 <= rect.bottom() - 4.0_f32 {
            let descender_pad = 3.0_f32;
            let avail_sub_h = (rect.bottom() - 4.0_f32 - y).max(0.0_f32);
            let sub_line_h = ui
                .ctx()
                .fonts_mut(|f| f.row_height(&FontId::proportional(10.2_f32)))
                .max(12.0_f32);
            let fit_h = (avail_sub_h - descender_pad).max(sub_line_h);
            let max_rows = ((fit_h / sub_line_h).floor() as usize).max(1);
            let sg = fit_docked_prose_galley(
                ui,
                sub_clean.as_ref(),
                10.2_f32,
                p.muted,
                well_fill,
                text_w,
                max_rows,
                fit_h,
                p,
                dark,
            );
            let sub_clip = Rect::from_min_max(
                pos2(pad_l, y),
                pos2(
                    pad_r,
                    (y + sg.size().y + descender_pad).min(rect.bottom() - 1.5_f32),
                ),
            );
            ui.painter()
                .with_clip_rect(base_clip.intersect(sub_clip))
                .galley(pos2(pad_l, y), sg, p.muted);
        }
        return;
    }

    // Message / Handoff / Delivery / Review
    let body_raw = if !relay.body_preview.trim().is_empty() {
        relay.body_preview.trim()
    } else {
        relay.headline.trim()
    };
    let body_clean = normalize_ellipsis(body_raw);
    let has_files = !relay.file_paths.is_empty() && well_h >= 56.0_f32;
    let body_clip = Rect::from_min_max(
        pos2(pad_l, y),
        pos2(
            pad_r,
            if has_files {
                (rect.bottom() - 21.0_f32).max(y + 12.0_f32)
            } else {
                (rect.bottom() - 4.0_f32).max(y + 12.0_f32)
            },
        ),
    );
    if !body_clean.is_empty() {
        let descender_pad = 3.0_f32;
        let font_size = if expanded_card { 11.0_f32 } else { 10.6_f32 };
        let body_line_h = ui
            .ctx()
            .fonts_mut(|f| f.row_height(&FontId::proportional(font_size)))
            .max(13.0_f32);
        let fit_h = (body_clip.height() - descender_pad).max(body_line_h);
        let max_rows = ((fit_h / body_line_h).floor() as usize).max(1);
        let bg = fit_docked_prose_galley(
            ui,
            body_clean.as_ref(),
            font_size,
            p.text,
            well_fill,
            text_w,
            max_rows,
            fit_h,
            p,
            dark,
        );
        let max_clip_y = if has_files {
            body_clip.max.y
        } else {
            (rect.bottom() - 1.5_f32).max(body_clip.max.y)
        };
        let snapped_clip = Rect::from_min_max(
            body_clip.min,
            pos2(
                body_clip.max.x,
                (body_clip.min.y + bg.size().y + descender_pad).min(max_clip_y),
            ),
        );
        ui.painter()
            .with_clip_rect(base_clip.intersect(snapped_clip))
            .galley(pos2(pad_l, y), bg, p.text);
    }

    if has_files {
        let file_leaf = short_target_leaf(&relay.file_paths[0]);
        let chip_txt = if relay.file_paths.len() > 1 {
            format!(
                "{} +{}",
                elide_filename_middle_chars(file_leaf, 24),
                relay.file_paths.len().saturating_sub(1)
            )
        } else {
            elide_filename_middle_chars(file_leaf, 30)
        };
        let chip_fill = widgets::dual_wash(p, dark, p.blue);
        let chip_ink = p.ink_on(p.blue, chip_fill);
        let cg = WidgetText::from(
            RichText::new(&chip_txt)
                .monospace()
                .size(10.0_f32)
                .color(chip_ink),
        )
        .into_galley(ui, Some(TextWrapMode::Truncate), text_w - 9.0_f32, TextStyle::Small);
        let csz = cg.size();
        let ch = (csz.y + 3.0_f32).max(16.5_f32);
        let cr = Rect::from_min_size(
            pos2(pad_l, rect.bottom() - ch - 2.5_f32),
            vec2((csz.x + 9.0_f32).min(text_w), ch),
        );
        painter.rect(
            cr,
            CornerRadius::same(4),
            chip_fill,
            Stroke::new(0.65_f32, widgets::dual_border(p, dark, p.blue)),
            StrokeKind::Inside,
        );
        painter.galley(
            pos2(cr.left() + 4.0_f32, cr.center().y - csz.y * 0.5_f32),
            cg,
            chip_ink,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn show_flow_expanded_diagram(
    ui: &mut Ui,
    view: &View,
    state: &mut StreamMonitorState,
    filtered: &[&FlowRelay],
    active_flow_id: Option<u64>,
    newest_first: bool,
    avail_w: f32,
    diagram_h: f32,
    focus: &mut Focus,
    p: theme::Palette,
    dark: bool,
) {
    let total = filtered.len();
    if total == 0 {
        return;
    }
    let min_card_w = 228.0_f32;
    let max_card_w = 290.0_f32;
    let card_h = EXPANDED_TRI_STAGE_CARD_H;
    let gap = 14.0_f32;
    let edge_pad_x = 6.0_f32;
    let stepper_gap = 8.0_f32;

    let display_index_of = |chrono_idx: usize| -> usize {
        if newest_first {
            total.saturating_sub(1).saturating_sub(chrono_idx)
        } else {
            chrono_idx
        }
    };
    let chrono_index_of = |disp_idx: usize| -> usize {
        if newest_first {
            total.saturating_sub(1).saturating_sub(disp_idx)
        } else {
            disp_idx
        }
    };

    let mut picked: Option<(u64, String, bool)> = None;
    let canvas_bg = if dark { p.plinth } else { p.canvas };
    let pad = Margin::symmetric(10, 6);
    let inner_w = (avail_w - f32::from(pad.left + pad.right) - 2.0_f32).max(200.0_f32);
    let inner_h = (diagram_h - f32::from(pad.top + pad.bottom) - 2.0_f32).max(142.0_f32);

    ui.allocate_ui_with_layout(
        vec2(avail_w, diagram_h),
        egui::Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(avail_w);
            ui.set_min_height(diagram_h);
            ui.set_max_height(diagram_h);

            let frame_r = egui::Frame::new()
                .fill(canvas_bg)
                .stroke(Stroke::new(0.9_f32, p.border))
                .corner_radius(CornerRadius::same(9))
                .inner_margin(pad)
                .show(ui, |ui| {
                    let canvas_rect =
                        Rect::from_min_size(ui.cursor().min, vec2(inner_w, inner_h));
                    design::paint_cached_dot_grid(
                        &ui.painter()
                            .with_clip_rect(ui.clip_rect().intersect(canvas_rect)),
                        canvas_rect,
                        p,
                        22.0_f32,
                        false,
                    );

                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);

                    let compact_rails = inner_w < 520.0_f32;
                    let left_btn_w = measure_edge_stepper_rail_w(ui, total, true, compact_rails);
                    let right_btn_w = measure_edge_stepper_rail_w(ui, total, false, compact_rails);
                    let left_rail_w = left_btn_w + stepper_gap;
                    let right_rail_w = right_btn_w + stepper_gap;

                    let win_id = egui::Id::new((
                        "stage-flow-expanded-window-start",
                        state.persona_filter.as_deref(),
                        state.flow_kind_filter as u8,
                        newest_first,
                    ));
                    let saved_start =
                        ui.ctx().data(|d| d.get_temp::<usize>(win_id).unwrap_or(0));

                    let solve = |desired_start: usize, anchor_to_end: bool| {
                        solve_whole_card_window(WholeCardWindowSpec {
                            total,
                            avail_w: inner_w,
                            desired_start,
                            anchor_to_end,
                            min_card_w,
                            max_card_w,
                            gap,
                            edge_pad_x,
                            left_rail_w,
                            right_rail_w,
                        })
                    };

                    let mut desired_start = saved_start;
                    let mut anchor_to_end = false;
                    let selection_changed =
                        state.last_scrolled_flow_id != active_flow_id || !state.last_flow_expanded;
                    let mut ensure_sel_disp: Option<usize> = None;

                    if state.flow_follow_live {
                        if newest_first {
                            desired_start = 0;
                        } else {
                            anchor_to_end = true;
                        }
                        state.last_scrolled_flow_id = active_flow_id;
                        state.last_flow_expanded = true;
                    } else if selection_changed {
                        state.last_scrolled_flow_id = active_flow_id;
                        state.last_flow_expanded = true;
                        if let Some(sel_disp) = active_flow_id
                            .and_then(|id| filtered.iter().position(|r| r.id == id))
                            .map(display_index_of)
                        {
                            ensure_sel_disp = Some(sel_disp);
                            let prov = solve(saved_start, false);
                            let in_view = sel_disp >= prov.start_idx
                                && sel_disp < prov.start_idx.saturating_add(prov.visible_count);
                            if !in_view {
                                if sel_disp.saturating_add(1) >= total {
                                    anchor_to_end = true;
                                } else {
                                    desired_start =
                                        sel_disp.saturating_sub(prov.visible_count / 2);
                                }
                            }
                        }
                    }

                    let mut win = solve(desired_start, anchor_to_end);
                    if let Some(sel_disp) = ensure_sel_disp {
                        let vis_end = win.start_idx.saturating_add(win.visible_count);
                        if sel_disp >= vis_end {
                            win = solve(sel_disp, sel_disp.saturating_add(1) >= total);
                        } else if sel_disp < win.start_idx {
                            win = solve(sel_disp, false);
                        }
                    }

                    let (diag_rect, _) =
                        ui.allocate_exact_size(vec2(inner_w, inner_h), Sense::hover());
                    let top_pad = ((inner_h - card_h) * 0.5_f32).clamp(2.0_f32, 12.0_f32);
                    let card_y = diag_rect.top() + top_pad;
                    let cards_left = diag_rect.left() + edge_pad_x + win.left_rail_reserved;
                    let card_w = win.card_w;
                    let stride = card_w + gap;

                    let mut next_start: Option<usize> =
                        (win.start_idx != saved_start).then_some(win.start_idx);
                    let mut manual_nav = false;

                    if win.hidden_left > 0 {
                        let left_rect = Rect::from_min_size(
                            pos2(diag_rect.left() + edge_pad_x, card_y),
                            vec2(left_btn_w, card_h),
                        );
                        if paint_edge_stepper_rail(
                            ui,
                            left_rect,
                            true,
                            win.hidden_left,
                            compact_rails,
                            p.blue,
                            win_id.with("left-rail"),
                            &format!("Show earlier relays ({} hidden on left)", win.hidden_left),
                            p,
                            dark,
                        ) {
                            next_start =
                                Some(win.start_idx.saturating_sub(win.visible_count.max(1)));
                            manual_nav = true;
                        }
                    }

                    for slot_i in 0..win.visible_count {
                        let disp_idx = win.start_idx.saturating_add(slot_i);
                        if disp_idx >= total {
                            break;
                        }
                        let chrono_idx = chrono_index_of(disp_idx);
                        let relay = filtered[chrono_idx];
                        let step_no = chrono_idx.saturating_add(1);
                        let is_selected = active_flow_id == Some(relay.id);
                        let from_hue =
                            actor_tone(view, &relay.from_actor, relay.from_is_operator, p);
                        let card_x = cards_left + (slot_i as f32) * stride;
                        let card_rect =
                            Rect::from_min_size(pos2(card_x, card_y), vec2(card_w, card_h));

                        // Inter-card baton connector across the gap between visible cards
                        if slot_i.saturating_add(1) < win.visible_count
                            && disp_idx.saturating_add(1) < total
                        {
                            let next_relay = filtered[chrono_index_of(disp_idx.saturating_add(1))];
                            let chained = if newest_first {
                                relays_form_baton_chain(next_relay, relay)
                            } else {
                                relays_form_baton_chain(relay, next_relay)
                            };
                            let cy = card_rect.top() + 29.0_f32;
                            let x0 = card_rect.right() + 1.0_f32;
                            let x1 = card_rect.right() + gap - 1.0_f32;
                            let painter = ui
                                .painter()
                                .with_clip_rect(ui.clip_rect().intersect(diag_rect));
                            if chained {
                                let glow_col = p.ink(from_hue);
                                painter.line_segment(
                                    [pos2(x0, cy), pos2(x1 - 5.0_f32, cy)],
                                    Stroke::new(5.0_f32, glow_col.gamma_multiply(0.18_f32)),
                                );
                                paint_vector_arrow(
                                    &painter,
                                    x0,
                                    x1,
                                    cy,
                                    glow_col,
                                    2.0_f32,
                                    6.2_f32,
                                    3.6_f32,
                                );
                            } else {
                                painter.line_segment(
                                    [pos2(x0 + 2.0_f32, cy), pos2(x1 - 2.0_f32, cy)],
                                    Stroke::new(0.95_f32, p.hairline),
                                );
                            }
                        }

                        let mut card_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .id_salt(("flow-tri-stage-card", relay.id))
                                .max_rect(card_rect)
                                .layout(egui::Layout::top_down(Align::Min)),
                        );
                        if paint_expanded_tri_stage_card(
                            &mut card_ui,
                            view,
                            relay,
                            step_no,
                            is_selected,
                            card_w,
                            card_h,
                            p,
                            dark,
                        ) {
                            picked = Some((
                                relay.id,
                                relay.from_actor.clone(),
                                relay.from_is_operator,
                            ));
                        }
                    }

                    if win.hidden_right > 0 {
                        let right_rect = Rect::from_min_size(
                            pos2(diag_rect.right() - edge_pad_x - right_btn_w, card_y),
                            vec2(right_btn_w, card_h),
                        );
                        if paint_edge_stepper_rail(
                            ui,
                            right_rect,
                            false,
                            win.hidden_right,
                            compact_rails,
                            p.blue,
                            win_id.with("right-rail"),
                            &format!("Show more relays ({} more on right)", win.hidden_right),
                            p,
                            dark,
                        ) {
                            next_start =
                                Some(win.start_idx.saturating_add(win.visible_count.max(1)));
                            manual_nav = true;
                        }
                    }

                    let wheel_step = consume_hwheel_card_step(
                        ui,
                        diag_rect,
                        win_id.with("wheel"),
                        win.hidden_left > 0,
                        win.hidden_right > 0,
                    );
                    if wheel_step > 0 {
                        next_start = Some(win.start_idx.saturating_add(wheel_step as usize));
                        manual_nav = true;
                    } else if wheel_step < 0 {
                        next_start = Some(win.start_idx.saturating_sub(wheel_step.unsigned_abs()));
                        manual_nav = true;
                    }

                    if manual_nav {
                        state.flow_follow_live = false;
                    }
                    if let Some(ns) = next_start {
                        ui.ctx().data_mut(|d| d.insert_temp(win_id, ns));
                        if manual_nav && ns != win.start_idx {
                            ui.ctx().request_repaint();
                        }
                    }
                });
            let _ = frame_r;
        },
    );

    if let Some((rid, actor, is_op)) = picked {
        state.selected_flow_id = Some(rid);
        state.flow_follow_live = false;
        if !is_op && !actor.is_empty() && view.model.persona(&actor).is_some() {
            *focus = Focus::Persona(actor);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_expanded_tri_stage_card(
    ui: &mut Ui,
    view: &View,
    relay: &FlowRelay,
    step_no: usize,
    selected: bool,
    card_w: f32,
    card_h: f32,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let from_hue = actor_tone(view, &relay.from_actor, relay.from_is_operator, p);
    let is_uncertain_cmd = relay
        .command
        .as_ref()
        .is_some_and(|c| c.is_live && c.live_state == "uncertain");
    let is_live_cmd = relay.command.as_ref().is_some_and(|c| c.is_live) && !is_uncertain_cmd;
    let accent = if relay.problem || is_uncertain_cmd {
        CORAL
    } else if is_live_cmd {
        TEAL
    } else if selected {
        p.blue
    } else {
        from_hue
    };
    let fill = if selected {
        p.panel
            .lerp_to_gamma(accent, if dark { 0.14_f32 } else { 0.08_f32 })
    } else if relay.problem || is_uncertain_cmd {
        p.panel
            .lerp_to_gamma(CORAL, if dark { 0.055_f32 } else { 0.03_f32 })
    } else {
        p.panel
    };
    let border = if selected {
        p.ink_on(accent, fill)
    } else if relay.problem || is_uncertain_cmd {
        p.border_for(CORAL)
    } else if is_live_cmd {
        p.border_for(TEAL)
    } else {
        p.border
    };
    let stroke_w = if selected { 1.5_f32 } else { 0.9_f32 };
    let margin = Margin::symmetric(10, 7);
    let inner_w = (card_w - f32::from(margin.left + margin.right) - stroke_w * 2.0_f32).max(160.0_f32);
    let inner_h = (card_h - f32::from(margin.top + margin.bottom) - stroke_w * 2.0_f32).max(100.0_f32);
    let stage1_h = 42.0_f32;
    let stage3_h = 17.0_f32;
    let gap_y = 4.0_f32;
    let stage2_h = (inner_h - stage1_h - stage3_h - gap_y * 2.0_f32).max(52.0_f32);

    let mut badge_rect: Option<Rect> = None;
    let frame_resp = egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(stroke_w, border))
        .corner_radius(CornerRadius::same(10))
        .shadow(p.shadow())
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height(inner_h);
            ui.set_max_height(inner_h);
            ui.spacing_mut().item_spacing.y = gap_y;

            // Stage 1 (38px): [22px From Sigil + Name] ────▶ [22px To Sigil + Name / ↻ Self (Turn N)]
            let (bridge_rect, _) = ui.allocate_exact_size(vec2(inner_w, stage1_h), Sense::hover());
            if ui.is_rect_visible(bridge_rect) {
                let cy = bridge_rect.center().y;

                // Left node: 22px From Sigil + Name + `#k · HH:MM`
                let from_sigil = Rect::from_min_size(
                    pos2(bridge_rect.left(), cy - 11.0_f32),
                    vec2(22.0_f32, 22.0_f32),
                );
                paint_actor_avatar(
                    ui,
                    view,
                    from_sigil,
                    &relay.from_actor,
                    relay.from_is_operator,
                    p,
                    dark,
                );
                let bridge_clip = ui.clip_rect().intersect(bridge_rect);
                let painter = ui.painter().with_clip_rect(bridge_clip);
                let from_name = clip(
                    &actor_display_name(view, &relay.from_actor, relay.from_is_operator),
                    13,
                );
                let fn_g = WidgetText::from(design::semibold(&from_name, 11.5_f32).color(p.text))
                    .into_galley(ui, Some(TextWrapMode::Truncate), 88.0_f32, TextStyle::Body);
                let fn_w = fn_g.size().x.min(88.0_f32);
                painter.galley(pos2(from_sigil.right() + 6.0_f32, bridge_rect.top() + 3.0_f32), fn_g, p.text);

                let step_sub = if relay.created > 0 {
                    format!("#{step_no} · {}", clock(relay.created))
                } else {
                    format!("#{step_no}")
                };
                let sub_g = WidgetText::from(
                    RichText::new(&step_sub)
                        .monospace()
                        .size(10.0_f32)
                        .color(p.muted),
                )
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let left_end = (from_sigil.right() + 6.0_f32 + fn_w.max(sub_g.size().x) + 8.0_f32)
                    .min(bridge_rect.left() + inner_w * 0.42_f32);
                painter.galley(
                    pos2(from_sigil.right() + 6.0_f32, bridge_rect.top() + 21.0_f32),
                    sub_g,
                    p.muted,
                );

                // Right node: [22px To Sigil + Name] or Destination Pill
                let right_start = match &relay.to {
                    RelayTarget::Peer(pid) => {
                        let to_hue = view.color(pid);
                        let to_name = clip(view.model.label(pid), 13);
                        let tn_g = WidgetText::from(
                            design::semibold(&to_name, 11.5_f32).color(p.ink_on(to_hue, fill)),
                        )
                        .into_galley(ui, Some(TextWrapMode::Truncate), 88.0_f32, TextStyle::Body);
                        let tnw = tn_g.size().x.min(88.0_f32);
                        let block_w = 22.0_f32 + 6.0_f32 + tnw;
                        let block_l = (bridge_rect.right() - block_w)
                            .max(bridge_rect.left() + inner_w * 0.58_f32);
                        let to_sigil = Rect::from_min_size(
                            pos2(block_l, cy - 11.0_f32),
                            vec2(22.0_f32, 22.0_f32),
                        );
                        paint_actor_avatar(ui, view, to_sigil, pid, false, p, dark);
                        let painter = ui.painter().with_clip_rect(bridge_clip);
                        painter.galley(
                            pos2(to_sigil.right() + 6.0_f32, cy - tn_g.size().y * 0.5_f32),
                            tn_g,
                            p.ink_on(to_hue, fill),
                        );
                        block_l - 8.0_f32
                    }
                    other => {
                        let (lbl, tone) = target_compact_spec(view, other, p);
                        let dfill = widgets::dual_wash(p, dark, tone);
                        let dink = p.ink_on(tone, dfill);
                        let dg = WidgetText::from(design::mono_bold(&lbl, 10.0_f32).color(dink))
                            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                        let dsz = dg.size();
                        let dw = (dsz.x + 14.0_f32).min(inner_w * 0.36_f32);
                        let dr = Rect::from_min_size(
                            pos2(bridge_rect.right() - dw, cy - 10.5_f32),
                            vec2(dw, 21.0_f32),
                        );
                        painter.rect(
                            dr,
                            CornerRadius::same(10),
                            dfill,
                            Stroke::new(0.85_f32, widgets::dual_border(p, dark, tone)),
                            StrokeKind::Inside,
                        );
                        painter.galley(
                            pos2(dr.center().x - dsz.x * 0.5_f32, dr.center().y - dsz.y * 0.5_f32),
                            dg,
                            dink,
                        );
                        dr.left() - 8.0_f32
                    }
                };

                // Center painted vector signal bridge (straight arrow + badge OR curved amber self-loop arc)
                let painter = ui.painter().with_clip_rect(bridge_clip);
                if right_start > left_end + 14.0_f32 {
                    let (badge_txt, badge_tone) = relay_badge_spec(relay, p);
                    let max_badge_w = (right_start - left_end - 8.0_f32).max(24.0_f32);
                    if relay.is_self_loop {
                        paint_self_loop_arc(
                            &painter,
                            left_end,
                            right_start,
                            cy + 9.5_f32,
                            p.ink(p.amber),
                            1.5_f32,
                        );
                        let bf = widgets::dual_wash(p, dark, badge_tone);
                        let bi = p.ink_on(badge_tone, bf);
                        let bg = WidgetText::from(design::mono_bold(&badge_txt, 10.0_f32).color(bi))
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Truncate),
                                max_badge_w,
                                TextStyle::Small,
                            );
                        let bsz = bg.size();
                        let bh = (bsz.y + 3.5_f32).max(16.5_f32);
                        let br = Rect::from_center_size(
                            pos2(
                                (left_end + right_start) * 0.5_f32,
                                bridge_rect.top() + bh * 0.5_f32 + 1.5_f32,
                            ),
                            vec2(bsz.x + 8.0_f32, bh),
                        );
                        badge_rect = Some(br);
                        painter.rect(
                            br,
                            CornerRadius::same(4),
                            bf,
                            Stroke::new(0.65_f32, widgets::dual_border(p, dark, badge_tone)),
                            StrokeKind::Inside,
                        );
                        painter.galley(
                            pos2(br.center().x - bsz.x * 0.5_f32, br.center().y - bsz.y * 0.5_f32),
                            bg,
                            bi,
                        );
                    } else {
                        paint_vector_arrow(
                            &painter,
                            left_end,
                            right_start,
                            cy + 8.5_f32,
                            p.ink(from_hue),
                            1.5_f32,
                            5.5_f32,
                            3.0_f32,
                        );
                        let bf = widgets::dual_wash(p, dark, badge_tone);
                        let bi = p.ink_on(badge_tone, bf);
                        let bg = WidgetText::from(design::mono_bold(&badge_txt, 10.0_f32).color(bi))
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Truncate),
                                max_badge_w,
                                TextStyle::Small,
                            );
                        let bsz = bg.size();
                        let bh = (bsz.y + 3.5_f32).max(16.5_f32);
                        let br = Rect::from_center_size(
                            pos2(
                                (left_end + right_start) * 0.5_f32,
                                bridge_rect.top() + bh * 0.5_f32 + 1.5_f32,
                            ),
                            vec2(bsz.x + 8.0_f32, bh),
                        );
                        badge_rect = Some(br);
                        painter.rect(
                            br,
                            CornerRadius::same(4),
                            bf,
                            Stroke::new(0.65_f32, widgets::dual_border(p, dark, badge_tone)),
                            StrokeKind::Inside,
                        );
                        painter.galley(
                            pos2(br.center().x - bsz.x * 0.5_f32, br.center().y - bsz.y * 0.5_f32),
                            bg,
                            bi,
                        );
                    }
                }
            }

            // Stage 2: Center Recessed Payload Capsule
            paint_flow_payload_well(
                ui,
                view,
                relay,
                PayloadWellSpec {
                    width: inner_w,
                    height: stage2_h,
                    expanded_card: true,
                },
                p,
                dark,
            );

            // Stage 3 (17px): Footer metadata + active indicator
            egui::Sides::new()
                .height(stage3_h)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        let meta = flow_card_footer_meta(view, relay);
                        let clean_meta = normalize_ellipsis(&meta);
                        ui.add(
                            egui::Label::new(
                                RichText::new(clean_meta.as_ref())
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(p.muted),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    },
                    |ui| {
                        let (lbl, col) = if selected {
                            ("• Inspecting", p.ink_on(p.blue, fill))
                        } else {
                            ("Select →", p.muted)
                        };
                        ui.add(
                            egui::Label::new(RichText::new(lbl).monospace().size(10.0_f32).color(col))
                                .extend()
                                .selectable(false),
                        );
                    },
                );
        })
        .response;

    design::specimen_card_chrome(
        ui.painter(),
        frame_resp.rect,
        10.0_f32,
        (selected || is_live_cmd || relay.problem).then_some(accent),
        p,
        dark,
    );

    let mut click_resp = ui
        .interact(
            frame_resp.rect,
            ui.id().with(("flow-tri-stage-click", relay.id)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    if let (Some(br), Some(tip)) = (badge_rect, relay_badge_tooltip(relay)) {
        if ui.rect_contains_pointer(br) {
            click_resp = click_resp.on_hover_text(tip);
        }
    }
    click_resp.clicked()
}

#[allow(clippy::too_many_arguments)]
fn show_flow_expanded_inspector(
    ui: &mut Ui,
    view: &View,
    state: &mut StreamMonitorState,
    ledger: &FileRevisionLedger,
    filtered: &[&FlowRelay],
    chrono_pos: usize,
    total: usize,
    avail_w: f32,
    inspector_h: f32,
    focus: &mut Focus,
    actions: &mut Actions,
    output: &mut DockOutput,
    p: theme::Palette,
    dark: bool,
) {
    let relay = filtered[chrono_pos];
    let has_prev = chrono_pos > 0;
    let has_next = chrono_pos.saturating_add(1) < total;

    // Lazy detail hydration (ZERO blank flash, ZERO spinner, ZERO request_repaint)
    let primary_key = relay.detail_key();
    let primary_detail: Option<Arc<FlowDetail>> = primary_key
        .as_ref()
        .and_then(|k| view.flow_details.peek(k).cloned());
    let primary_loading = primary_key.as_ref().is_some_and(|k| {
        if primary_detail.is_none() && !view.flow_details.is_loading(k) {
            actions.push(Action::RequestFlowDetail(k.clone()));
            true
        } else {
            view.flow_details.is_loading(k)
        }
    });

    // Also lazily hydrate attached TurnResponse detail if distinct from primary key
    let resp_key = relay
        .response
        .as_ref()
        .filter(|r| !r.response_digest.is_empty())
        .map(|r| r.detail_key());
    let resp_detail: Option<Arc<FlowDetail>> = match (&primary_key, &resp_key) {
        (Some(pk), Some(rk)) if pk == rk => primary_detail.clone(),
        (_, Some(rk)) => {
            let cached = view.flow_details.peek(rk).cloned();
            if cached.is_none() && !view.flow_details.is_loading(rk) {
                actions.push(Action::RequestFlowDetail(rk.clone()));
            }
            cached
        }
        _ => None,
    };

    let mut step_delta: i8 = 0;
    let mut copy_clicked = false;
    let mut open_bench_handle: Option<String> = None;
    let mut focus_from = false;

    let pad = Margin::symmetric(12, 8);
    let inner_w = (avail_w - f32::from(pad.left + pad.right) - 2.0_f32).max(200.0_f32);
    let inner_h = (inspector_h - f32::from(pad.top + pad.bottom) - 2.0_f32).max(160.0_f32);

    ui.allocate_ui_with_layout(
        vec2(avail_w, inspector_h),
        egui::Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(avail_w);
            ui.set_min_height(inspector_h);
            ui.set_max_height(inspector_h);

            egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(0.9_f32, p.border))
                .corner_radius(CornerRadius::same(9))
                .shadow(p.shadow())
                .inner_margin(pad)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.y = 6.0_f32;

                    // Header (24px): Prev/Next + [18px From] From → [To / ↻ Self] + kind + HH:MM:SS UTC + work | Copy · Command Bench ↗ · Focus
                    egui::Sides::new()
                        .height(24.0_f32)
                        .spacing(8.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                ui.add_enabled_ui(has_prev, |ui| {
                                    if theater_pill_btn(ui, "‹", false, p.muted, p, dark)
                                        .on_hover_text("Previous relay in sequence")
                                        .clicked()
                                    {
                                        step_delta = -1;
                                    }
                                });
                                ui.add_enabled_ui(has_next, |ui| {
                                    if theater_pill_btn(ui, "›", false, p.muted, p, dark)
                                        .on_hover_text("Next relay in sequence")
                                        .clicked()
                                    {
                                        step_delta = 1;
                                    }
                                });

                                let (fr, _) = ui.allocate_exact_size(
                                    vec2(18.0_f32, 18.0_f32),
                                    Sense::hover(),
                                );
                                paint_actor_avatar(
                                    ui,
                                    view,
                                    fr,
                                    &relay.from_actor,
                                    relay.from_is_operator,
                                    p,
                                    dark,
                                );
                                let from_name = actor_display_name(
                                    view,
                                    &relay.from_actor,
                                    relay.from_is_operator,
                                );
                                let from_hue =
                                    actor_tone(view, &relay.from_actor, relay.from_is_operator, p);
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(&from_name, 12.5_f32)
                                            .color(p.ink(from_hue)),
                                    )
                                    .extend()
                                    .selectable(false),
                                );

                                let arrow_str = if relay.is_self_loop { "↻" } else { "→" };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(arrow_str)
                                            .monospace()
                                            .size(12.0_f32)
                                            .color(if relay.is_self_loop {
                                                p.ink(p.amber)
                                            } else {
                                                p.muted
                                            }),
                                    )
                                    .extend()
                                    .selectable(false),
                                );

                                match &relay.to {
                                    RelayTarget::Peer(pid) => {
                                        let (tr, _) = ui.allocate_exact_size(
                                            vec2(18.0_f32, 18.0_f32),
                                            Sense::hover(),
                                        );
                                        paint_actor_avatar(ui, view, tr, pid, false, p, dark);
                                        let to_hue = view.color(pid);
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(view.model.label(pid), 12.5_f32)
                                                    .color(p.ink(to_hue)),
                                            )
                                            .extend()
                                            .selectable(false),
                                        );
                                    }
                                    other => {
                                        let (lbl, tone) = target_compact_spec(view, other, p);
                                        paint_micro_tag(ui, &lbl, tone, 10.0_f32, p, dark);
                                    }
                                }

                                let (badge_txt, badge_tone) = relay_badge_spec(relay, p);
                                paint_micro_tag_with_tip(
                                    ui,
                                    &badge_txt,
                                    badge_tone,
                                    10.0_f32,
                                    relay_badge_tooltip(relay),
                                    p,
                                    dark,
                                );

                                if relay.created > 0 {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!(
                                                "{} UTC",
                                                clock_hms(relay.created)
                                            ))
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(p.muted),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                }
                                if !relay.work_id.is_empty() {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!(
                                                "· {}",
                                                clip(view.model.work_title(&relay.work_id), 28)
                                            ))
                                            .size(11.0_f32)
                                            .color(p.muted),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                }
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                if !relay.from_is_operator
                                    && !relay.from_actor.is_empty()
                                    && view.model.persona(&relay.from_actor).is_some()
                                {
                                    let flbl = format!(
                                        "Focus {}",
                                        clip(view.model.label(&relay.from_actor), 12)
                                    );
                                    if theater_pill_btn(
                                        ui,
                                        &flbl,
                                        false,
                                        view.color(&relay.from_actor),
                                        p,
                                        dark,
                                    )
                                    .clicked()
                                    {
                                        focus_from = true;
                                    }
                                }
                                if let Some(cmd) = &relay.command {
                                    if !cmd.receipt_handle.is_empty()
                                        && theater_pill_btn(
                                            ui,
                                            "Command Bench ↗",
                                            false,
                                            TEAL,
                                            p,
                                            dark,
                                        )
                                        .on_hover_text("Open full receipt in Command Bench")
                                        .clicked()
                                    {
                                        open_bench_handle = Some(cmd.receipt_handle.clone());
                                    }
                                }
                                if theater_pill_btn(ui, "Copy", false, p.blue, p, dark)
                                    .on_hover_text("Copy output / content to clipboard")
                                    .clicked()
                                {
                                    copy_clicked = true;
                                }
                            },
                        );

                    let body_h = ui.available_height().max(110.0_f32);
                    if let Some(cmd) = &relay.command {
                        if relay.kind == FlowRelayKind::Command {
                            paint_command_terminal_inspector(
                                ui,
                                view,
                                ledger,
                                cmd,
                                primary_detail.as_deref(),
                                primary_loading,
                                &mut state.cmd_stream_tab,
                                &mut state.term_rows_cache,
                                inner_w,
                                body_h,
                                focus,
                                actions,
                                output,
                                p,
                                dark,
                            );
                        } else {
                            paint_exchange_response_inspector(
                                ui,
                                view,
                                ledger,
                                relay,
                                primary_detail.as_deref(),
                                resp_detail.as_deref(),
                                primary_loading,
                                inner_w,
                                body_h,
                                focus,
                                actions,
                                output,
                                p,
                                dark,
                            );
                        }
                    } else {
                        paint_exchange_response_inspector(
                            ui,
                            view,
                            ledger,
                            relay,
                            primary_detail.as_deref(),
                            resp_detail.as_deref(),
                            primary_loading,
                            inner_w,
                            body_h,
                            focus,
                            actions,
                            output,
                            p,
                            dark,
                        );
                    }
                });
        },
    );

    if copy_clicked {
        let clip_text = build_relay_copy_text(
            relay,
            primary_detail.as_deref(),
            resp_detail.as_deref(),
        );
        ui.ctx().copy_text(clip_text);
    }
    if let Some(handle) = open_bench_handle {
        actions.push(Action::OpenCommandReceipt(handle));
    }
    if focus_from {
        *focus = Focus::Persona(relay.from_actor.clone());
    }
    if step_delta < 0 && has_prev {
        let prev = filtered[chrono_pos.saturating_sub(1)];
        state.selected_flow_id = Some(prev.id);
        state.flow_follow_live = false;
        if !prev.from_is_operator && !prev.from_actor.is_empty() && view.model.persona(&prev.from_actor).is_some() {
            *focus = Focus::Persona(prev.from_actor.clone());
        }
    } else if step_delta > 0 && has_next {
        let next = filtered[chrono_pos.saturating_add(1)];
        state.selected_flow_id = Some(next.id);
        state.flow_follow_live = false;
        if !next.from_is_operator && !next.from_actor.is_empty() && view.model.persona(&next.from_actor).is_some() {
            *focus = Focus::Persona(next.from_actor.clone());
        }
    }
}

fn build_relay_copy_text(
    relay: &FlowRelay,
    primary_detail: Option<&FlowDetail>,
    resp_detail: Option<&FlowDetail>,
) -> String {
    if relay.kind == FlowRelayKind::Command {
        if let Some(cmd) = &relay.command {
            let (cmd_line, stdout, stderr) = match primary_detail {
                Some(FlowDetail::CommandStreams {
                    full_command_line,
                    stdout_text,
                    stderr_text,
                    ..
                }) => (
                    if full_command_line.is_empty() {
                        cmd.command_line.as_str()
                    } else {
                        full_command_line.as_str()
                    },
                    stdout_text.as_str(),
                    stderr_text.as_str(),
                ),
                _ => (
                    cmd.command_line.as_str(),
                    cmd.stdout_preview.as_str(),
                    cmd.stderr_preview.as_str(),
                ),
            };
            let mut out = format!("$ {cmd_line}\n");
            if !stdout.is_empty() {
                out.push_str("\n[stdout]\n");
                out.push_str(stdout);
                if !stdout.ends_with('\n') {
                    out.push('\n');
                }
            }
            if !stderr.is_empty() {
                out.push_str("\n[stderr]\n");
                out.push_str(stderr);
                if !stderr.ends_with('\n') {
                    out.push('\n');
                }
            }
            return out;
        }
    }
    let mut parts = Vec::new();
    match primary_detail {
        Some(FlowDetail::PeerExchange { full_text, .. }) if !full_text.trim().is_empty() => {
            parts.push(full_text.clone());
        }
        Some(FlowDetail::TurnResponse {
            headline,
            work_reason,
            continuation_detail,
            ..
        }) => {
            if !headline.trim().is_empty() {
                parts.push(headline.clone());
            }
            if !work_reason.trim().is_empty() && work_reason != headline {
                parts.push(work_reason.clone());
            }
            if !continuation_detail.trim().is_empty() {
                parts.push(format!("Next: {continuation_detail}"));
            }
        }
        _ => {
            if let Some(full) = relay.full_body.as_deref().filter(|s| !s.trim().is_empty()) {
                parts.push(full.to_owned());
            } else if !relay.body_preview.trim().is_empty() {
                parts.push(relay.body_preview.clone());
            } else if !relay.headline.trim().is_empty() {
                parts.push(relay.headline.clone());
            }
        }
    }
    if let Some(FlowDetail::TurnResponse {
        work_reason,
        working_note,
        ..
    }) = resp_detail
    {
        if !work_reason.trim().is_empty() && !parts.iter().any(|p| p.contains(work_reason)) {
            parts.push(format!("Decision: {work_reason}"));
        }
        if let Some(note) = working_note.as_deref().filter(|s| !s.trim().is_empty()) {
            parts.push(format!("Note: {note}"));
        }
    }
    parts.join("\n\n")
}

fn text_edge_sig(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut h = 0xcbf2_9ce4_8422_2325_u64 ^ (bytes.len() as u64);
    let head = &bytes[..bytes.len().min(16)];
    let tail = &bytes[bytes.len().saturating_sub(16)..];
    for &b in head.iter().chain(tail.iter()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn push_line_ranges(text: &str, is_stderr: bool, rows: &mut Vec<CachedTermRow>) {
    if text.is_empty() {
        return;
    }
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut line_no = 1usize;
    while start < bytes.len() {
        let mut end = start;
        while end < bytes.len() && bytes[end] != b'\n' {
            end += 1;
        }
        let next_start = if end < bytes.len() { end + 1 } else { end };
        let content_end = if end > start && bytes[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        rows.push(CachedTermRow::Line {
            line_no,
            start,
            end: content_end,
            is_stderr,
        });
        line_no = line_no.saturating_add(1);
        start = next_start;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_command_terminal_inspector(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    cmd: &CommandRunSummary,
    detail: Option<&FlowDetail>,
    is_loading: bool,
    stream_tab: &mut CommandStreamTab,
    term_rows_cache: &mut Option<TermRowsCache>,
    avail_w: f32,
    avail_h: f32,
    focus: &mut Focus,
    actions: &mut Actions,
    output: &mut DockOutput,
    p: theme::Palette,
    dark: bool,
) {
    let (
        full_cmd_line,
        stdout_text,
        stdout_total,
        stdout_trunc,
        stderr_text,
        stderr_total,
        stderr_trunc,
        is_hydrated,
    ) = match detail {
        Some(FlowDetail::CommandStreams {
            full_command_line,
            stdout_text,
            stdout_total_bytes,
            stdout_truncated,
            stderr_text,
            stderr_total_bytes,
            stderr_truncated,
            ..
        }) => (
            if full_command_line.is_empty() {
                cmd.command_line.as_str()
            } else {
                full_command_line.as_str()
            },
            stdout_text.as_str(),
            *stdout_total_bytes,
            *stdout_truncated,
            stderr_text.as_str(),
            *stderr_total_bytes,
            *stderr_truncated,
            true,
        ),
        _ => (
            cmd.command_line.as_str(),
            cmd.stdout_preview.as_str(),
            cmd.stdout_bytes,
            !cmd.stdout_complete,
            cmd.stderr_preview.as_str(),
            cmd.stderr_bytes,
            !cmd.stderr_complete,
            false,
        ),
    };

    // 1. Command Banner: `$ <full_command_line>` + exit pill + duration + directory_mode + output file chips
    let banner_fill = if dark { p.plinth } else { p.field };
    egui::Frame::new()
        .fill(banner_fill)
        .stroke(Stroke::new(0.8_f32, p.hairline))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width((avail_w - 22.0_f32).max(160.0_f32));
            ui.spacing_mut().item_spacing.y = 4.0_f32;

            let display_cmd = strip_workspace_prefixes(full_cmd_line, view.root);
            ui.add(
                egui::Label::new(
                    design::mono_bold(format!("$ {display_cmd}"), 11.2_f32).color(p.text),
                )
                .wrap()
                .selectable(true),
            );

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
                let (exit_txt, exit_tone) = if cmd.is_live {
                    if cmd.live_state == "uncertain" {
                        ("Uncertain outcome".to_owned(), CORAL)
                    } else if cmd.live_state == "pending" {
                        ("Queued".to_owned(), p.amber)
                    } else {
                        ("Running…".to_owned(), TEAL)
                    }
                } else if cmd.timed_out {
                    ("Timed out".to_owned(), CORAL)
                } else if cmd.cancelled {
                    ("Cancelled".to_owned(), CORAL)
                } else if cmd.success && !cmd.problem {
                    match cmd.exit_code {
                        Some(c) => (format!("✓ Exit {c}"), theme::GREEN),
                        None => ("✓ Success".to_owned(), theme::GREEN),
                    }
                } else {
                    match cmd.exit_code {
                        Some(c) => (format!("✗ Exit {c}"), CORAL),
                        None => ("✗ Failed".to_owned(), CORAL),
                    }
                };
                paint_micro_tag(ui, &exit_txt, exit_tone, 10.0_f32, p, dark);

                if let Some(ms) = cmd.elapsed_ms {
                    ui.label(
                        RichText::new(format_duration_ms(ms))
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted),
                    );
                }
                let dir_mode = cmd.directory_mode.trim();
                let dir_leaf = short_target_leaf(&cmd.working_directory);
                let dir_txt = if !dir_mode.is_empty() {
                    if dir_leaf.is_empty()
                        || dir_leaf == "."
                        || dir_leaf.eq_ignore_ascii_case(dir_mode)
                    {
                        dir_mode.to_owned()
                    } else {
                        format!("{dir_mode} · {dir_leaf}")
                    }
                } else if !dir_leaf.is_empty() && dir_leaf != "." {
                    dir_leaf.to_owned()
                } else {
                    String::new()
                };
                if !dir_txt.is_empty() {
                    ui.label(
                        RichText::new(dir_txt)
                            .monospace()
                            .size(9.5_f32)
                            .color(p.muted),
                    );
                }
                if let Some(err) = cmd.error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    paint_micro_tag(ui, &clip(err, 48), CORAL, 10.0_f32, p, dark);
                }
                for path in cmd.outputs.iter().take(6) {
                    paint_clickable_file_or_ref_chip(
                        ui,
                        view,
                        ledger,
                        path,
                        &cmd.actor,
                        p.blue,
                        focus,
                        actions,
                        output,
                        p,
                        dark,
                    );
                }
                for missing in cmd.missing_outputs.iter().take(3) {
                    paint_micro_tag(
                        ui,
                        &format!("missing: {}", short_target_leaf(missing)),
                        CORAL,
                        10.0_f32,
                        p,
                        dark,
                    );
                }
            });
        });

    // 2. Stream toggle sub-bar (22px): Combined | stdout (N B) | stderr (M B)
    let stderr_has_bytes = stderr_total > 0 || !stderr_text.is_empty();
    let stdout_lbl = format!("stdout ({})", format_bytes(stdout_total));
    let stderr_lbl = format!("stderr ({})", format_bytes(stderr_total));
    egui::Sides::new()
        .height(22.0_f32)
        .spacing(8.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                if theater_pill_btn(
                    ui,
                    "Combined",
                    *stream_tab == CommandStreamTab::Combined,
                    p.blue,
                    p,
                    dark,
                )
                .clicked()
                {
                    *stream_tab = CommandStreamTab::Combined;
                }
                if theater_pill_btn(
                    ui,
                    &stdout_lbl,
                    *stream_tab == CommandStreamTab::Stdout,
                    TEAL,
                    p,
                    dark,
                )
                .clicked()
                {
                    *stream_tab = CommandStreamTab::Stdout;
                }
                if theater_pill_btn(
                    ui,
                    &stderr_lbl,
                    *stream_tab == CommandStreamTab::Stderr,
                    if stderr_has_bytes { CORAL } else { p.muted },
                    p,
                    dark,
                )
                .clicked()
                {
                    *stream_tab = CommandStreamTab::Stderr;
                }
            },
            |ui| {
                let status_str = if is_loading && !is_hydrated {
                    "Hydrating full output…"
                } else if stdout_trunc || stderr_trunc {
                    "Truncated at 1 MiB cap"
                } else if is_hydrated {
                    "Full stream"
                } else {
                    "Inline preview"
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(status_str)
                            .monospace()
                            .size(9.2_f32)
                            .color(p.muted),
                    )
                    .extend()
                    .selectable(false),
                );
            },
        );

    // 3. Terminal Stream + Dedicated "↻ CONSUMED BY NEXT TURN" Callout Card
    let rem_h = ui.available_height().max(96.0_f32).min(avail_h);
    let side_by_side = cmd.next_turn.is_some() && avail_w >= 860.0_f32;

    let actor_state = actor_now_state(view, &cmd.actor, &cmd.work_id);
    if side_by_side {
        let gap_x = 10.0_f32;
        let term_w = ((avail_w - gap_x) * 0.65_f32).floor().max(320.0_f32);
        let rx_w = (avail_w - term_w - gap_x).max(240.0_f32);
        ui.allocate_ui_with_layout(
            vec2(avail_w, rem_h),
            egui::Layout::left_to_right(Align::Min),
            |ui| {
                ui.spacing_mut().item_spacing.x = gap_x;
                paint_monospace_terminal_box(
                    ui,
                    cmd,
                    *stream_tab,
                    is_hydrated,
                    stdout_text,
                    stderr_text,
                    stderr_total,
                    term_rows_cache,
                    term_w,
                    rem_h,
                    p,
                    dark,
                );
                if let Some(rx) = &cmd.next_turn {
                    paint_next_turn_callout_card(ui, rx, actor_state, rx_w, rem_h, p, dark);
                }
            },
        );
    } else if let Some(rx) = &cmd.next_turn {
        let rx_h = (rem_h * 0.34_f32).clamp(72.0_f32, 122.0_f32);
        let term_h = (rem_h - rx_h - 6.0_f32).max(76.0_f32);
        paint_monospace_terminal_box(
            ui,
            cmd,
            *stream_tab,
            is_hydrated,
            stdout_text,
            stderr_text,
            stderr_total,
            term_rows_cache,
            avail_w,
            term_h,
            p,
            dark,
        );
        paint_next_turn_callout_card(ui, rx, actor_state, avail_w, rx_h, p, dark);
    } else {
        paint_monospace_terminal_box(
            ui,
            cmd,
            *stream_tab,
            is_hydrated,
            stdout_text,
            stderr_text,
            stderr_total,
            term_rows_cache,
            avail_w,
            rem_h,
            p,
            dark,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_monospace_terminal_box(
    ui: &mut Ui,
    cmd: &CommandRunSummary,
    stream_tab: CommandStreamTab,
    is_hydrated: bool,
    stdout_text: &str,
    stderr_text: &str,
    stderr_total: u64,
    term_rows_cache: &mut Option<TermRowsCache>,
    box_w: f32,
    box_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    let stdout_sig = text_edge_sig(stdout_text);
    let stderr_sig = text_edge_sig(stderr_text);
    let cache_hit = term_rows_cache.as_ref().is_some_and(|c| {
        c.cmd_id == cmd.id
            && c.stream_tab == stream_tab
            && c.is_hydrated == is_hydrated
            && c.stdout_len == stdout_text.len()
            && c.stderr_len == stderr_text.len()
            && c.stderr_total == stderr_total
            && c.stdout_sig == stdout_sig
            && c.stderr_sig == stderr_sig
    });
    if !cache_hit {
        let mut rows: Vec<CachedTermRow> = Vec::new();
        match stream_tab {
            CommandStreamTab::Stdout => {
                push_line_ranges(stdout_text, false, &mut rows);
            }
            CommandStreamTab::Stderr => {
                push_line_ranges(stderr_text, true, &mut rows);
            }
            CommandStreamTab::Combined => {
                if !stdout_text.is_empty() {
                    push_line_ranges(stdout_text, false, &mut rows);
                }
                if !stderr_text.is_empty() {
                    if !stdout_text.is_empty() {
                        rows.push(CachedTermRow::Section {
                            label: format!("stderr ({})", format_bytes(stderr_total)),
                            is_stderr: true,
                        });
                    }
                    push_line_ranges(stderr_text, true, &mut rows);
                }
            }
        }
        *term_rows_cache = Some(TermRowsCache {
            cmd_id: cmd.id,
            stream_tab,
            is_hydrated,
            stdout_len: stdout_text.len(),
            stderr_len: stderr_text.len(),
            stderr_total,
            stdout_sig,
            stderr_sig,
            rows,
        });
    }
    let rows: &[CachedTermRow] = term_rows_cache
        .as_ref()
        .map_or(&[], |c| c.rows.as_slice());

    let term_fill = if dark { p.plinth } else { p.field };
    let stderr_wash = p
        .panel
        .lerp_to_gamma(CORAL, if dark { 0.14_f32 } else { 0.09_f32 });
    let stderr_ink = p.ink_on(CORAL, stderr_wash);
    let pad = Margin::symmetric(6, 5);
    let inner_w = (box_w - f32::from(pad.left + pad.right) - 2.0_f32).max(120.0_f32);
    let inner_h = (box_h - f32::from(pad.top + pad.bottom) - 2.0_f32).max(40.0_f32);
    const ROW_H: f32 = 16.5_f32;
    const GUTTER_W: f32 = 38.0_f32;

    ui.allocate_ui_with_layout(
        vec2(box_w, box_h),
        egui::Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(box_w);
            ui.set_min_height(box_h);
            ui.set_max_height(box_h);

            egui::Frame::new()
                .fill(term_fill)
                .stroke(Stroke::new(0.85_f32, p.hairline))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(pad)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);

                    if rows.is_empty() {
                        let empty_msg = if cmd.is_live {
                            if cmd.live_state == "uncertain" {
                                "Command outcome is uncertain — verify external side effects before re-running."
                            } else {
                                "Command is currently running — captured streams will hydrate when the receipt completes."
                            }
                        } else if stream_tab == CommandStreamTab::Stderr {
                            "No stderr output captured."
                        } else if stream_tab == CommandStreamTab::Stdout {
                            "No stdout output captured."
                        } else if !cmd.outputs.is_empty() {
                            "No stdout/stderr text captured; command produced output files listed above."
                        } else {
                            "(no stdout or stderr captured)"
                        };
                        ui.add_space(6.0_f32);
                        ui.label(
                            RichText::new(empty_msg)
                                .monospace()
                                .size(10.5_f32)
                                .color(p.muted),
                        );
                        return;
                    }

                    // Zero vertical item spacing so `show_rows` pitch matches ROW_H exactly
                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                    egui::ScrollArea::both()
                        .id_salt(("flow-cmd-terminal", cmd.id, stream_tab as u8))
                        .min_scrolled_height(inner_h)
                        .max_height(inner_h)
                        .auto_shrink([false, false])
                        .show_rows(ui, ROW_H, rows.len(), |ui, range| {
                            let row_min_w = ui.available_width().max(inner_w);
                            for idx in range {
                                match &rows[idx] {
                                    CachedTermRow::Section { label, is_stderr } => {
                                        let (r, _) = ui.allocate_exact_size(
                                            vec2(row_min_w, ROW_H),
                                            Sense::hover(),
                                        );
                                        let painter = ui.painter();
                                        let col = if *is_stderr { stderr_ink } else { p.muted };
                                        let cy = r.center().y;
                                        painter.line_segment(
                                            [pos2(r.left() + 4.0_f32, cy), pos2(r.left() + 26.0_f32, cy)],
                                            Stroke::new(1.0_f32, col.gamma_multiply(0.45_f32)),
                                        );
                                        let g = painter.layout_no_wrap(
                                            label.clone(),
                                            FontId::monospace(9.5_f32),
                                            col,
                                        );
                                        let tx = r.left() + 32.0_f32;
                                        let tw = g.size().x;
                                        painter.galley(pos2(tx, cy - g.size().y * 0.5_f32), g, col);
                                        painter.line_segment(
                                            [pos2(tx + tw + 6.0_f32, cy), pos2(r.right() - 4.0_f32, cy)],
                                            Stroke::new(1.0_f32, col.gamma_multiply(0.45_f32)),
                                        );
                                    }
                                    CachedTermRow::Line {
                                        line_no,
                                        start,
                                        end,
                                        is_stderr,
                                    } => {
                                        let line_text = if *is_stderr {
                                            stderr_text.get(*start..*end).unwrap_or("")
                                        } else {
                                            stdout_text.get(*start..*end).unwrap_or("")
                                        };
                                        let row_top = ui.cursor().min;
                                        let bg_rect =
                                            Rect::from_min_size(row_top, vec2(row_min_w, ROW_H));
                                        if *is_stderr {
                                            ui.painter().rect_filled(
                                                bg_rect,
                                                CornerRadius::ZERO,
                                                stderr_wash,
                                            );
                                            ui.painter().rect_filled(
                                                Rect::from_min_size(
                                                    row_top,
                                                    vec2(2.0_f32, ROW_H),
                                                ),
                                                CornerRadius::ZERO,
                                                p.ink(CORAL),
                                            );
                                        }
                                        ui.allocate_ui_with_layout(
                                            vec2(row_min_w, ROW_H),
                                            egui::Layout::left_to_right(Align::Center),
                                            |ui| {
                                                ui.set_min_height(ROW_H);
                                                ui.set_max_height(ROW_H);
                                                ui.spacing_mut().item_spacing.x = 6.0_f32;

                                                // Subtle line-number gutter
                                                let (gr, _) = ui.allocate_exact_size(
                                                    vec2(GUTTER_W, ROW_H),
                                                    Sense::hover(),
                                                );
                                                let g_col = if *is_stderr {
                                                    p.ink_on(stderr_ink, p.plinth)
                                                } else {
                                                    p.muted_subtle()
                                                };
                                                ui.painter().text(
                                                    pos2(gr.right() - 5.0_f32, gr.center().y),
                                                    Align2::RIGHT_CENTER,
                                                    format!("{line_no}"),
                                                    FontId::monospace(9.5_f32),
                                                    g_col,
                                                );
                                                ui.painter().line_segment(
                                                    [
                                                        pos2(gr.right(), gr.top()),
                                                        pos2(gr.right(), gr.bottom()),
                                                    ],
                                                    Stroke::new(
                                                        0.7_f32,
                                                        p.hairline.gamma_multiply(0.85_f32),
                                                    ),
                                                );

                                                let text_col = if *is_stderr {
                                                    stderr_ink
                                                } else {
                                                    p.text
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(line_text)
                                                            .monospace()
                                                            .size(11.0_f32)
                                                            .color(text_col),
                                                    )
                                                    .extend()
                                                    .selectable(true),
                                                );
                                            },
                                        );
                                    }
                                }
                            }
                        });
                });
        },
    );
}

fn stream_message_markdown(ui: &mut Ui, text: &str, body_size: f32) {
    ui.scope(|ui| {
        ui.style_mut()
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(body_size));
        ui.style_mut().text_styles.insert(
            TextStyle::Monospace,
            FontId::monospace((body_size - 1.5_f32).max(10.0_f32)),
        );
        document::message_markdown(ui, text);
    });
}

fn paint_next_turn_callout_card(
    ui: &mut Ui,
    rx: &NextTurnReaction,
    actor_state: Option<NowState>,
    card_w: f32,
    card_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    let fill = p
        .panel
        .lerp_to_gamma(p.amber, if dark { 0.11_f32 } else { 0.065_f32 });
    let ink = p.ink_on(p.amber, fill);
    let pad = Margin::symmetric(10, 7);
    let inner_w = (card_w - f32::from(pad.left + pad.right) - 2.0_f32).max(120.0_f32);
    let inner_h = (card_h - f32::from(pad.top + pad.bottom) - 2.0_f32).max(40.0_f32);

    ui.allocate_ui_with_layout(
        vec2(card_w, card_h),
        egui::Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(card_w);
            ui.set_min_height(card_h);
            ui.set_max_height(card_h);

            let frame_resp = egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(0.95_f32, widgets::dual_border(p, dark, p.amber)))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(pad)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.y = 5.0_f32;

                    egui::Sides::new()
                        .height(20.0_f32)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        design::mono_bold("↻ CONSUMED BY NEXT TURN", 10.0_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(ink),
                                    )
                                    .extend()
                                    .selectable(false),
                                );
                            },
                            |ui| {
                                let (turn_meta, tone) = match resolve_work_status_chip(
                                    &rx.work_status,
                                    actor_state,
                                    p,
                                ) {
                                    Some((lbl, tone)) => {
                                        (format!("Turn #{} · {lbl}", rx.turn_no), tone)
                                    }
                                    None => (format!("Turn #{}", rx.turn_no), p.muted),
                                };
                                paint_micro_tag(ui, &turn_meta, tone, 10.0_f32, p, dark);
                            },
                        );

                    let scroll_h = ui.available_height().max(24.0_f32);
                    egui::ScrollArea::vertical()
                        .id_salt(("flow-next-turn-rx", &rx.invocation_id, rx.turn_no))
                        .min_scrolled_height(scroll_h)
                        .max_height(scroll_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width().max(110.0_f32));
                            ui.spacing_mut().item_spacing.y = 5.0_f32;

                            let reason = rx.work_reason.trim();
                            if !reason.is_empty() {
                                stream_message_markdown(ui, reason, 11.5_f32);
                            }
                            let cont = rx.continuation_detail.trim();
                            if !cont.is_empty() && cont != reason {
                                ui.add_space(2.0_f32);
                                ui.label(
                                    design::mono_bold("NEXT", 10.0_f32)
                                        .extra_letter_spacing(0.6_f32)
                                        .color(p.muted),
                                );
                                stream_message_markdown(ui, cont, 10.8_f32);
                            }
                            if !rx.next_tools.is_empty() {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
                                    ui.label(
                                        RichText::new("Next tools:")
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(ink),
                                    );
                                    for tool in &rx.next_tools {
                                        paint_micro_tag(ui, tool, TEAL, 10.0_f32, p, dark);
                                    }
                                });
                            }
                        });
                })
                .response;

            // Left amber accent stripe inside card
            let r = frame_resp.rect;
            ui.painter().rect_filled(
                Rect::from_min_max(
                    pos2(r.left() + 1.5_f32, r.top() + 5.0_f32),
                    pos2(r.left() + 4.0_f32, r.bottom() - 5.0_f32),
                ),
                CornerRadius::same(2),
                p.ink(p.amber),
            );
        },
    );
}

fn humanize_maintenance_summary(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "no_change" | "unchanged" | "none"
    ) {
        return "Workbench & compass unchanged (healthy exit)".to_owned();
    }
    let (kv_part, note_part) = if let Some((head, tail)) = trimmed.split_once(':') {
        if head.contains('=') {
            (head.trim(), Some(tail.trim()).filter(|s| !s.is_empty()))
        } else {
            let head_lower = head.trim().to_ascii_lowercase();
            let note = tail.trim();
            return match head_lower.as_str() {
                "no_change" | "unchanged" | "none" if !note.is_empty() => {
                    format!("Workbench & compass unchanged — {note}")
                }
                "no_change" | "unchanged" | "none" => {
                    "Workbench & compass unchanged (healthy exit)".to_owned()
                }
                _ => trimmed.to_owned(),
            };
        }
    } else if trimmed.contains('=') {
        (trimmed, None)
    } else {
        return trimmed.to_owned();
    };

    let mut clauses: Vec<String> = Vec::new();
    for piece in kv_part.split(';') {
        let p = piece.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((k, v)) = p.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_ascii_lowercase();
            let phrase = match (key.as_str(), val.as_str()) {
                ("character", "no_change" | "preserve" | "unchanged" | "none") => {
                    "Compass: Retained (healthy exit)".to_owned()
                }
                ("character", "change" | "evolve" | "update" | "updated" | "revised") => {
                    "Compass: Updated".to_owned()
                }
                ("archive", "no_change" | "unchanged" | "none") => "Archive: Unchanged".to_owned(),
                ("archive", "change" | "save" | "saved" | "update" | "updated") => {
                    "Archive: Updated".to_owned()
                }
                ("workbench", "no_change" | "unchanged" | "none") => {
                    "Workbench: Unchanged".to_owned()
                }
                ("workbench", "change" | "update" | "updated") => "Workbench: Updated".to_owned(),
                _ => {
                    let k_clean = key.replace('_', " ");
                    let v_clean = val.replace('_', " ");
                    let mut kc = k_clean.chars();
                    let k_cap = match kc.next() {
                        Some(f) => format!("{}{}", f.to_uppercase(), kc.as_str()),
                        None => k_clean,
                    };
                    format!("{k_cap}: {v_clean}")
                }
            };
            clauses.push(phrase);
        } else {
            clauses.push(p.to_owned());
        }
    }

    let joined = clauses.join(" · ");
    match (joined.is_empty(), note_part) {
        (true, Some(n)) => n.to_owned(),
        (false, Some(n)) => format!("{joined} — {n}"),
        (false, None) => joined,
        (true, None) => trimmed.to_owned(),
    }
}

fn humanize_next_model_summary(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "preserve" | "no_change" | "keep" | "retain" => {
            "Compass retained (no epoch change)".to_owned()
        }
        "evolve" | "update" | "change" | "revise" => {
            "Compass scheduled for epoch revision".to_owned()
        }
        "initialize" | "init" => "Forging initial Epoch 1 character compass".to_owned(),
        _ => {
            let cleaned = trimmed.replace('_', " ");
            let mut chars = cleaned.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

fn humanize_appraisal_choice(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let (head, note) = match trimmed.split_once(':') {
        Some((h, t)) => (h.trim(), Some(t.trim()).filter(|s| !s.is_empty())),
        None => (trimmed, None),
    };
    let head_human = match head.to_ascii_lowercase().as_str() {
        "keep" | "preserve" | "retain" => Some("Kept active weather reading"),
        "refresh" | "reappraise" | "update" | "revise" => Some("Refreshed weather appraisal"),
        _ => None,
    };
    match (head_human, note) {
        (Some(label), Some(reason)) => format!("{label} — {reason}"),
        (Some(label), None) => label.to_owned(),
        (None, _) => {
            let cleaned = trimmed.replace('_', " ");
            let mut chars = cleaned.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

fn normalized_text_match(a: &str, b: &str) -> bool {
    let ta = a.trim();
    let tb = b.trim();
    !ta.is_empty() && !tb.is_empty() && (ta.eq_ignore_ascii_case(tb) || ta.contains(tb) || tb.contains(ta))
}

#[allow(clippy::too_many_arguments)]
fn paint_exchange_response_inspector(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    relay: &FlowRelay,
    primary_detail: Option<&FlowDetail>,
    resp_detail: Option<&FlowDetail>,
    is_loading: bool,
    avail_w: f32,
    avail_h: f32,
    focus: &mut Focus,
    actions: &mut Actions,
    output: &mut DockOutput,
    p: theme::Palette,
    dark: bool,
) {
    let well_fill = if dark { p.plinth } else { p.field };
    let pad = Margin::symmetric(10, 8);
    let inner_w = (avail_w - f32::from(pad.left + pad.right) - 2.0_f32).max(160.0_f32);
    let inner_h = (avail_h - f32::from(pad.top + pad.bottom) - 2.0_f32).max(60.0_f32);

    egui::Frame::new()
        .fill(well_fill)
        .stroke(Stroke::new(0.8_f32, p.hairline))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(pad)
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height(inner_h);
            ui.set_max_height(inner_h);

            egui::ScrollArea::vertical()
                .id_salt(("flow-exchange-inspector", relay.id))
                .min_scrolled_height(inner_h)
                .max_height(inner_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let text_w = ui.available_width().max(140.0_f32);
                    ui.set_width(text_w);
                    ui.spacing_mut().item_spacing.y = 7.0_f32;

                    // Verdict / reply-to / hydration meta strip
                    let reply_to = match primary_detail {
                        Some(FlowDetail::PeerExchange {
                            reply_to: Some(rt), ..
                        }) if !rt.trim().is_empty() => Some(rt.as_str()),
                        Some(FlowDetail::TurnResponse {
                            reply_to: Some(rt), ..
                        }) if !rt.trim().is_empty() => Some(rt.as_str()),
                        _ => resp_detail
                            .and_then(|d| match d {
                                FlowDetail::TurnResponse {
                                    reply_to: Some(rt), ..
                                } if !rt.trim().is_empty() => Some(rt.as_str()),
                                _ => None,
                            })
                            .or_else(|| {
                                relay
                                    .reply_to
                                    .as_deref()
                                    .filter(|s| !s.trim().is_empty())
                            })
                            .or_else(|| {
                                relay
                                    .response
                                    .as_ref()
                                    .and_then(|r| r.reply_to.as_deref())
                                    .filter(|s| !s.trim().is_empty())
                            }),
                    };
                    if relay.verdict.is_some() || reply_to.is_some() || is_loading {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
                            if let Some(v) = relay.verdict.as_deref().filter(|s| !s.trim().is_empty()) {
                                let v_tone = if relay.problem { CORAL } else { theme::GREEN };
                                let v_label = humanize_verdict_label(v);
                                if !v_label.is_empty() {
                                    paint_micro_tag(ui, &v_label, v_tone, 10.0_f32, p, dark);
                                }
                            }
                            if let Some(rt) = reply_to.filter(|s| !s.trim().is_empty()) {
                                ui.label(
                                    RichText::new(format!("In reply to {rt}"))
                                        .monospace()
                                        .size(9.5_f32)
                                        .color(p.muted),
                                );
                            }
                            if is_loading && primary_detail.is_none() {
                                ui.label(
                                    RichText::new("Hydrating full text…")
                                        .monospace()
                                        .size(9.2_f32)
                                        .color(p.muted),
                                );
                            }
                        });
                    }

                    // Main full message / handoff / review text
                    let main_body: &str = match primary_detail {
                        Some(FlowDetail::PeerExchange { full_text, .. })
                            if !full_text.trim().is_empty() =>
                        {
                            full_text.trim()
                        }
                        Some(FlowDetail::TurnResponse { headline, .. })
                            if !headline.trim().is_empty() =>
                        {
                            headline.trim()
                        }
                        _ => relay
                            .full_body
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                let bp = relay.body_preview.trim();
                                (!bp.is_empty()).then_some(bp)
                            })
                            .unwrap_or(relay.headline.trim()),
                    };

                    if !main_body.is_empty() {
                        stream_message_markdown(ui, main_body, 12.2_f32);
                    }

                    // Attached Turn Response details (`work.reason`, `continuation`, DecisionV5 fields, `working_note`, `operations`)
                    fn trim_non_empty(opt: Option<&str>) -> Option<&str> {
                        opt.map(str::trim).filter(|s| !s.is_empty())
                    }
                    struct TurnInfo<'a> {
                        status: &'a str,
                        reason: &'a str,
                        cont: &'a str,
                        stance_effect: Option<&'a str>,
                        reply_to: Option<&'a str>,
                        maintenance_summary: Option<&'a str>,
                        next_model_summary: Option<&'a str>,
                        appraisal_choice: Option<&'a str>,
                        working_note: Option<&'a str>,
                        operations: Option<&'a [(String, String, String)]>,
                    }
                    let turn_info = match resp_detail.or(primary_detail) {
                        Some(FlowDetail::TurnResponse {
                            work_reason,
                            continuation_detail,
                            stance_effect,
                            reply_to: detail_reply_to,
                            maintenance_summary,
                            next_model_summary,
                            appraisal_choice,
                            working_note,
                            operations,
                            ..
                        }) => Some(TurnInfo {
                            status: relay
                                .response
                                .as_ref()
                                .map(|r| r.work_status.as_str())
                                .unwrap_or(""),
                            reason: work_reason.as_str(),
                            cont: continuation_detail.as_str(),
                            stance_effect: trim_non_empty(stance_effect.as_deref()).or_else(|| {
                                trim_non_empty(
                                    relay
                                        .response
                                        .as_ref()
                                        .and_then(|r| r.stance_effect.as_deref()),
                                )
                            }),
                            reply_to: trim_non_empty(detail_reply_to.as_deref()).or_else(|| {
                                trim_non_empty(
                                    relay.response.as_ref().and_then(|r| r.reply_to.as_deref()),
                                )
                            }),
                            maintenance_summary: trim_non_empty(maintenance_summary.as_deref())
                                .or_else(|| {
                                    trim_non_empty(
                                        relay
                                            .response
                                            .as_ref()
                                            .and_then(|r| r.maintenance_summary.as_deref()),
                                    )
                                }),
                            next_model_summary: trim_non_empty(next_model_summary.as_deref())
                                .or_else(|| {
                                    trim_non_empty(
                                        relay
                                            .response
                                            .as_ref()
                                            .and_then(|r| r.next_model_summary.as_deref()),
                                    )
                                }),
                            appraisal_choice: trim_non_empty(appraisal_choice.as_deref()).or_else(
                                || {
                                    trim_non_empty(
                                        relay
                                            .response
                                            .as_ref()
                                            .and_then(|r| r.appraisal_choice.as_deref()),
                                    )
                                },
                            ),
                            working_note: trim_non_empty(working_note.as_deref()).or_else(|| {
                                trim_non_empty(
                                    relay
                                        .response
                                        .as_ref()
                                        .and_then(|r| r.working_note.as_deref()),
                                )
                            }),
                            operations: Some(operations.as_slice()),
                        }),
                        _ => relay.response.as_ref().map(|r| TurnInfo {
                            status: r.work_status.as_str(),
                            reason: r.work_reason.as_str(),
                            cont: r.continuation_detail.as_str(),
                            stance_effect: trim_non_empty(r.stance_effect.as_deref()),
                            reply_to: trim_non_empty(r.reply_to.as_deref()),
                            maintenance_summary: trim_non_empty(r.maintenance_summary.as_deref()),
                            next_model_summary: trim_non_empty(r.next_model_summary.as_deref()),
                            appraisal_choice: trim_non_empty(r.appraisal_choice.as_deref()),
                            working_note: trim_non_empty(r.working_note.as_deref()),
                            operations: None,
                        }),
                    };

                    if let Some(ti) = turn_info {
                        let status = ti.status;
                        let reason = ti.reason.trim();
                        let cont = ti.cont.trim();
                        let stance_eff = ti.stance_effect;
                        let reply_to_val = ti
                            .reply_to
                            .filter(|s| Some(*s) != reply_to.map(str::trim));
                        let appraisal_human = ti
                            .appraisal_choice
                            .map(humanize_appraisal_choice)
                            .filter(|s| !s.is_empty());
                        let maintenance_human = ti
                            .maintenance_summary
                            .map(humanize_maintenance_summary)
                            .filter(|s| !s.is_empty());
                        let next_model_human = ti
                            .next_model_summary
                            .map(humanize_next_model_summary)
                            .filter(|s| !s.is_empty());
                        let ops = ti.operations;

                        // Deduplicate repeated lines across main_body, reason, continuation, and working_note.
                        let show_reason = !reason.is_empty() && !normalized_text_match(main_body, reason);
                        let show_cont = !cont.is_empty()
                            && !normalized_text_match(main_body, cont)
                            && (!show_reason || !normalized_text_match(reason, cont));
                        let note = ti.working_note.filter(|wn| {
                            !normalized_text_match(main_body, wn)
                                && (!show_reason || !normalized_text_match(reason, wn))
                                && (!show_cont || !normalized_text_match(cont, wn))
                        });

                        let has_bench_receipt = appraisal_human.is_some()
                            || maintenance_human.is_some()
                            || next_model_human.is_some()
                            || stance_eff.is_some()
                            || note.is_some();
                        let has_ops = ops.is_some_and(|o| !o.is_empty())
                            || relay
                                .response
                                .as_ref()
                                .is_some_and(|r| !r.op_tools.is_empty());
                        let has_turn_content = show_reason
                            || show_cont
                            || reply_to_val.is_some()
                            || has_bench_receipt
                            || has_ops;

                        if has_turn_content {
                            ui.add_space(6.0_f32);
                            let (div_r, _) = ui.allocate_exact_size(
                                vec2(text_w.max(120.0_f32), 1.0_f32),
                                Sense::hover(),
                            );
                            ui.painter().line_segment(
                                [
                                    pos2(div_r.left(), div_r.center().y),
                                    pos2(div_r.right(), div_r.center().y),
                                ],
                                Stroke::new(0.8_f32, p.hairline),
                            );
                            ui.add_space(6.0_f32);

                            let paint_bench_check_sections = |ui: &mut Ui| {
                                ui.spacing_mut().item_spacing.y = 4.0_f32;
                                let mut need_gap = false;
                                if let Some(ref app) = appraisal_human {
                                    ui.label(
                                        design::mono_bold("COMPASS APPRAISAL", 9.6_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(p.ink(p.purple)),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(app).size(11.2_f32).color(p.text),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                    need_gap = true;
                                }
                                if let Some(ref maint) = maintenance_human {
                                    if need_gap {
                                        ui.add_space(9.0_f32);
                                    }
                                    ui.label(
                                        design::mono_bold("BENCH MAINTENANCE", 9.6_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(p.muted),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(maint).size(11.2_f32).color(p.text),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                    need_gap = true;
                                }
                                if let Some(ref nm) = next_model_human {
                                    if need_gap {
                                        ui.add_space(9.0_f32);
                                    }
                                    ui.label(
                                        design::mono_bold("COMPASS CONTINUITY", 9.6_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(p.muted),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(nm).size(11.0_f32).color(p.text),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                    need_gap = true;
                                } else if let Some(se) = stance_eff {
                                    if need_gap {
                                        ui.add_space(9.0_f32);
                                    }
                                    ui.label(
                                        design::mono_bold("STANCE", 9.6_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(p.muted),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            design::italic(se, 11.2_f32).color(p.muted),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                    need_gap = true;
                                }
                                if let Some(wn) = note {
                                    if need_gap {
                                        ui.add_space(9.0_f32);
                                    }
                                    ui.label(
                                        design::mono_bold("WORKING NOTE", 9.6_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(p.muted),
                                    );
                                    stream_message_markdown(ui, wn, 11.0_f32);
                                }
                            };

                            let paint_craft_and_ops = |ui: &mut Ui| {
                                ui.spacing_mut().item_spacing.y = 5.0_f32;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.label(
                                        design::mono_bold("TURN DECISION & CONTEXT", 10.0_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(p.ink(p.blue)),
                                    );
                                    if let Some((lbl, tone)) =
                                        resolve_work_status_chip(status, None, p)
                                    {
                                        paint_micro_tag(ui, lbl, tone, 10.0_f32, p, dark);
                                    }
                                });
                                if show_reason {
                                    stream_message_markdown(ui, reason, 11.5_f32);
                                }
                                if show_cont {
                                    ui.add_space(8.0_f32);
                                    ui.label(
                                        design::mono_bold("NEXT STEP", 9.6_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(p.muted),
                                    );
                                    stream_message_markdown(ui, cont, 11.0_f32);
                                }
                                if let Some(rt) = reply_to_val {
                                    ui.add_space(8.0_f32);
                                    ui.label(
                                        design::mono_bold("REPLY TO", 9.6_f32)
                                            .extra_letter_spacing(0.6_f32)
                                            .color(p.muted),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(rt)
                                                .monospace()
                                                .size(10.5_f32)
                                                .color(p.text),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                }
                                if let Some(op_list) = ops.filter(|o| !o.is_empty()) {
                                    ui.add_space(8.0_f32);
                                    ui.label(
                                        design::mono_bold(
                                            format!("CRAFT & OPS ({})", op_list.len()),
                                            9.6_f32,
                                        )
                                        .extra_letter_spacing(0.5_f32)
                                        .color(p.muted),
                                    );
                                    for (_id, tool, summary) in op_list.iter().take(12) {
                                        let verb = super::human_tool_verb(tool);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
                                            paint_micro_tag_with_tip(
                                                ui,
                                                &verb,
                                                TEAL,
                                                10.0_f32,
                                                Some(tool.as_str()),
                                                p,
                                                dark,
                                            );
                                            if !summary.trim().is_empty() {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(summary.trim())
                                                            .size(10.5_f32)
                                                            .color(p.text),
                                                    )
                                                    .wrap()
                                                    .selectable(true),
                                                );
                                            }
                                        });
                                    }
                                } else if let Some(resp) = &relay.response {
                                    if !resp.op_tools.is_empty() {
                                        ui.add_space(8.0_f32);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
                                            ui.label(
                                                RichText::new("Craft:")
                                                    .monospace()
                                                    .size(10.0_f32)
                                                    .color(p.muted),
                                            );
                                            for tool in &resp.op_tools {
                                                let verb = super::human_tool_verb(tool);
                                                paint_micro_tag_with_tip(
                                                    ui,
                                                    &verb,
                                                    TEAL,
                                                    10.0_f32,
                                                    Some(tool.as_str()),
                                                    p,
                                                    dark,
                                                );
                                            }
                                        });
                                    }
                                }
                            };

                            let use_two_cols = text_w >= 640.0_f32 && has_bench_receipt;
                            if use_two_cols {
                                let col_gap = 14.0_f32;
                                let left_w = ((text_w - col_gap) * 0.56_f32).floor().max(260.0_f32);
                                let right_w = (text_w - col_gap - left_w).max(220.0_f32);
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = col_gap;
                                    ui.vertical(|ui| {
                                        ui.set_width(left_w);
                                        paint_craft_and_ops(ui);
                                    });
                                    ui.vertical(|ui| {
                                        ui.set_width(right_w);
                                        let card_fill = p.panel.lerp_to_gamma(
                                            p.purple,
                                            if dark { 0.055_f32 } else { 0.03_f32 },
                                        );
                                        egui::Frame::new()
                                            .fill(card_fill)
                                            .stroke(Stroke::new(0.75_f32, p.hairline))
                                            .corner_radius(CornerRadius::same(7))
                                            .inner_margin(Margin::symmetric(10, 8))
                                            .show(ui, |ui| {
                                                ui.set_width((right_w - 22.0_f32).max(180.0_f32));
                                                paint_bench_check_sections(ui);
                                            });
                                    });
                                });
                            } else {
                                ui.vertical(|ui| {
                                    ui.set_width(text_w.max(120.0_f32));
                                    paint_craft_and_ops(ui);
                                    if has_bench_receipt {
                                        ui.add_space(10.0_f32);
                                        paint_bench_check_sections(ui);
                                    }
                                });
                            }
                        }
                    }

                    // Attached file paths & resource reference chips (`asset:`, `object:`, `delivery:`)
                    let mut all_refs: Vec<String> = Vec::new();
                    let mut seen: BTreeSet<String> = BTreeSet::new();
                    for path in &relay.file_paths {
                        if seen.insert(path.clone()) {
                            all_refs.push(path.clone());
                        }
                    }
                    for r in &relay.references {
                        if seen.insert(r.clone()) {
                            all_refs.push(r.clone());
                        }
                    }
                    if let Some(FlowDetail::PeerExchange { references, .. }) = primary_detail {
                        for r in references {
                            if seen.insert(r.clone()) {
                                all_refs.push(r.clone());
                            }
                        }
                    }

                    if !all_refs.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0_f32, 4.0_f32);
                            ui.label(
                                design::mono_bold("FILES & REFS", 10.0_f32).color(p.muted),
                            );
                            for r in &all_refs {
                                let tone = if is_openable_resource(r) {
                                    p.accent
                                } else {
                                    p.blue
                                };
                                paint_clickable_file_or_ref_chip(
                                    ui,
                                    view,
                                    ledger,
                                    r,
                                    &relay.from_actor,
                                    tone,
                                    focus,
                                    actions,
                                    output,
                                    p,
                                    dark,
                                );
                            }
                        });
                    }
                });
        });
}

fn normalize_lookup_path(raw: &str) -> &str {
    raw.trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
}

fn resolve_revision_for_path<'a>(
    item: &str,
    preferred_actor: &str,
    ledger: &'a FileRevisionLedger,
) -> Option<&'a FileRevision> {
    if let Some(idxs) = ledger.by_path.get(item) {
        if let Some(rev) = idxs
            .iter()
            .rev()
            .filter_map(|&i| ledger.revisions.get(i))
            .find(|r| !preferred_actor.is_empty() && r.persona_id == preferred_actor)
            .or_else(|| idxs.last().and_then(|&i| ledger.revisions.get(i)))
        {
            return Some(rev);
        }
    }
    let norm = normalize_lookup_path(item);
    if norm.is_empty() {
        return None;
    }
    if norm != item {
        if let Some(idxs) = ledger.by_path.get(norm) {
            if let Some(rev) = idxs.last().and_then(|&i| ledger.revisions.get(i)) {
                return Some(rev);
            }
        }
    }
    let leaf = short_target_leaf(norm);
    let mut best: Option<(&FileRevision, u8)> = None;
    for (path, idxs) in &ledger.by_path {
        let pnorm = normalize_lookup_path(path);
        let rank = if pnorm == norm {
            3u8
        } else if pnorm.ends_with(norm) || norm.ends_with(pnorm) {
            2u8
        } else if !leaf.is_empty() && short_target_leaf(pnorm) == leaf {
            1u8
        } else {
            continue;
        };
        let cand = idxs
            .iter()
            .rev()
            .filter_map(|&i| ledger.revisions.get(i))
            .find(|r| !preferred_actor.is_empty() && r.persona_id == preferred_actor)
            .or_else(|| idxs.last().and_then(|&i| ledger.revisions.get(i)));
        if let Some(rev) = cand {
            let take = match best {
                None => true,
                Some((prev, prev_rank)) => {
                    rank > prev_rank || (rank == prev_rank && rev.sort_order > prev.sort_order)
                }
            };
            if take {
                best = Some((rev, rank));
            }
        }
    }
    best.map(|(rev, _)| rev)
}

fn resolve_artifact_ref_for_path(item: &str, view: &View) -> Option<String> {
    let norm = normalize_lookup_path(item);
    let leaf = short_target_leaf(norm);
    for d in &view.model.deliveries {
        for art in &d.artifacts {
            if art.reference.is_empty() {
                continue;
            }
            let ap = normalize_lookup_path(&art.path);
            if ap == norm
                || (!norm.is_empty() && (ap.ends_with(norm) || norm.ends_with(ap)))
                || (!leaf.is_empty() && (art.name == leaf || short_target_leaf(ap) == leaf))
            {
                return Some(art.reference.clone());
            }
        }
    }
    None
}

enum FileChipAction {
    Resource(String),
    Delta { rev_id: u64, persona_id: String },
    FileViewer,
}

#[allow(clippy::too_many_arguments)]
fn paint_clickable_file_or_ref_chip(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    item: &str,
    relay_actor: &str,
    tone: Color32,
    focus: &mut Focus,
    actions: &mut Actions,
    output: &mut DockOutput,
    p: theme::Palette,
    dark: bool,
) {
    let openable = is_openable_resource(item);
    let matched_rev = (!openable)
        .then(|| resolve_revision_for_path(item, relay_actor, ledger))
        .flatten();
    let matched_asset_ref = (!openable && matched_rev.is_none())
        .then(|| resolve_artifact_ref_for_path(item, view))
        .flatten();

    let chip_action = if openable {
        FileChipAction::Resource(item.to_owned())
    } else if let Some(rev) = matched_rev {
        FileChipAction::Delta {
            rev_id: rev.id,
            persona_id: rev.persona_id.clone(),
        }
    } else if let Some(reference) = matched_asset_ref {
        FileChipAction::Resource(reference)
    } else {
        FileChipAction::FileViewer
    };

    let has_direct_target = !matches!(chip_action, FileChipAction::FileViewer);
    let label = if openable {
        format!("{} ↗", clip(item, 32))
    } else {
        let (tag, _) = widgets::format_pill(item);
        format!(
            "{tag} · {} ↗",
            elide_filename_middle_chars(short_target_leaf(item), 26)
        )
    };

    let resp = theater_pill_btn(ui, &label, has_direct_target, tone, p, dark);
    resp.context_menu(|ui| {
        ui.small(item);
        if ui.button("Copy path").clicked() {
            ui.ctx().copy_text(item.to_owned());
            ui.close();
        }
    });
    let resp = resp.on_hover_ui(|ui| {
        let primary_hint = match &chip_action {
            FileChipAction::Resource(_) => "Click to open resource",
            FileChipAction::Delta { .. } => "Click to open visual diff on Stage",
            FileChipAction::FileViewer => "Click to open File Viewer",
        };
        ui.label(format!("{item}\n{primary_hint} · Right-click to copy path"));
    });
    if resp.clicked() {
        match chip_action {
            FileChipAction::Resource(reference) => {
                actions.push(Action::OpenResource(reference));
            }
            FileChipAction::Delta { rev_id, persona_id } => {
                if !persona_id.is_empty() && view.model.persona(&persona_id).is_some() {
                    *focus = Focus::Persona(persona_id);
                }
                output.select_revision = Some(rev_id);
                output.open_delta_on_stage = Some(rev_id);
            }
            FileChipAction::FileViewer => {
                actions.push(Action::FileViewer);
            }
        }
    }
}
