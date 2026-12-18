//! Canonical, single-source-of-truth 4-tray `Snapshot.data` and `DecisionV4`
//! JSON accessors plus reusable dual-path SQLite JSON expressions.
//!
//! Every accessor checks the canonical 4-tray (`tray_1_compass`,
//! `tray_2_commission`, `tray_3_chosen_pages`, `tray_4_receipt`) or
//! `DecisionV4` (`maintenance`) path first, then falls back cleanly to legacy
//! top-level keys so retained historical archives remain readable and
//! verifiable without parallel ad-hoc parsing code.

use serde_json::{Map, Value};

// ---------------------------------------------------------------------------
// Tray 4 (`tray_4_receipt`) — recovery manifests, image audit, prefix bytes
// ---------------------------------------------------------------------------

/// Return the active context-recovery manifest if present, checking
/// `tray_4_receipt.context_recovery` first and falling back to legacy
/// top-level `context_recovery`. Returns `&Value::Null` when absent.
pub fn context_recovery(data: &Value) -> &Value {
    let tray = &data["tray_4_receipt"]["context_recovery"];
    if !tray.is_null() {
        tray
    } else {
        &data["context_recovery"]
    }
}

/// Return the active output-recovery manifest if present, checking
/// `tray_4_receipt.output_recovery` first and falling back to legacy
/// top-level `output_recovery`. Returns `&Value::Null` when absent.
pub fn output_recovery(data: &Value) -> &Value {
    let tray = &data["tray_4_receipt"]["output_recovery"];
    if !tray.is_null() {
        tray
    } else {
        &data["output_recovery"]
    }
}

/// Return `true` iff `data` carries a non-null context-recovery manifest.
pub fn has_context_recovery(data: &Value) -> bool {
    !context_recovery(data).is_null()
}

/// Return `true` iff `data` carries a non-null output-recovery manifest.
pub fn has_output_recovery(data: &Value) -> bool {
    !output_recovery(data).is_null()
}

/// Return the ordered image accounting entries from `tray_4_receipt.images`,
/// falling back to legacy `context_accounting.images`.
pub fn receipt_images(data: &Value) -> &[Value] {
    data["tray_4_receipt"]["images"]
        .as_array()
        .or_else(|| data["context_accounting"]["images"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return the recorded developer/system prefix byte count from
/// `tray_4_receipt.developer_prefix_bytes`, falling back to legacy
/// top-level `developer_prefix_bytes` and
/// `context_accounting.developer_prefix_bytes`.
pub fn developer_prefix_bytes(data: &Value) -> Option<u64> {
    data["tray_4_receipt"]["developer_prefix_bytes"]
        .as_u64()
        .or_else(|| data["developer_prefix_bytes"].as_u64())
        .or_else(|| data["context_accounting"]["developer_prefix_bytes"].as_u64())
}

// ---------------------------------------------------------------------------
// Tray 1 (`tray_1_compass`) — character compass & weather basis
// ---------------------------------------------------------------------------

/// Return the Tray 1 compass object (`tray_1_compass` or transitional
/// `compass`) when present as a JSON object.
pub fn compass(data: &Value) -> Option<&Value> {
    data.get("tray_1_compass")
        .filter(|v| v.is_object())
        .or_else(|| data.get("compass").filter(|v| v.is_object()))
}

/// Return `true` iff the supplied inclinations came from a contextual weather
/// evaluation (`tray_1_compass.basis == "contextual"` or legacy
/// `last_contextual_evaluation.outputs` is an object).
pub fn is_contextual_basis(data: &Value) -> bool {
    compass(data)
        .and_then(|c| c["basis"].as_str())
        .is_some_and(|b| b == "contextual")
        || data["last_contextual_evaluation"]["outputs"].is_object()
}

/// Return the exact retained evaluation reference supplied to the decision:
/// `tray_1_compass.weather.reference` (only when `basis == "contextual"`), then
/// legacy `last_contextual_evaluation.reference` (only when its `outputs`
/// object was supplied), then `baseline_character.reference`.
pub fn evaluation_reference(data: &Value) -> Option<&str> {
    compass(data)
        .filter(|&c| c["basis"].as_str() == Some("contextual"))
        .and_then(|c| c["weather"]["reference"].as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if data["last_contextual_evaluation"]["outputs"].is_object() {
                data["last_contextual_evaluation"]["reference"]
                    .as_str()
                    .filter(|s| !s.is_empty())
            } else {
                None
            }
        })
        .or_else(|| {
            data["baseline_character"]["reference"]
                .as_str()
                .filter(|s| !s.is_empty())
        })
}

// ---------------------------------------------------------------------------
// Tray 2 (`tray_2_commission`) — commission, inbox, peers, continuity
// ---------------------------------------------------------------------------

/// Return the `tray_2_commission` JSON object map when present.
pub fn commission(data: &Value) -> Option<&Map<String, Value>> {
    data.get("tray_2_commission").and_then(Value::as_object)
}

/// Look up `key` inside `tray_2_commission` when present, falling back to
/// top-level `data[key]` for historical pre-4-tray snapshots.
pub fn commission_field<'a>(data: &'a Value, key: &str) -> &'a Value {
    if let Some(tray) = commission(data) {
        if let Some(value) = tray.get(key) {
            return value;
        }
    }
    &data[key]
}

/// Return `tray_2_commission.new_events` (or legacy `new_events`) as an
/// optional slice, distinguishing a missing register from an empty array.
pub fn new_events_opt(data: &Value) -> Option<&[Value]> {
    data["tray_2_commission"]["new_events"]
        .as_array()
        .or_else(|| data["new_events"].as_array())
        .map(Vec::as_slice)
}

/// Return `tray_2_commission.new_events` (or legacy `new_events`), defaulting
/// to an empty slice when absent.
pub fn new_events(data: &Value) -> &[Value] {
    new_events_opt(data).unwrap_or(&[])
}

/// Return the supplied `participation` object from `tray_2_commission` or
/// legacy top-level `data["participation"]`.
pub fn participation(data: &Value) -> &Value {
    commission_field(data, "participation")
}

/// Return the supplied `decision_continuity` object from `tray_2_commission`
/// or legacy top-level `data["decision_continuity"]`.
pub fn decision_continuity(data: &Value) -> &Value {
    commission_field(data, "decision_continuity")
}

/// Return the non-empty prior handoff `working_note`, checking
/// `tray_2_commission.working_note` (or top-level `working_note`) first and
/// falling back to `decision_continuity.previous_work_decision.working_note`.
pub fn working_note(data: &Value) -> Option<&str> {
    commission_field(data, "working_note")
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            decision_continuity(data)["previous_work_decision"]["working_note"]
                .as_str()
                .filter(|s| !s.is_empty())
        })
}

/// Return controlling `user_messages` from `tray_2_commission` or legacy
/// top-level `user_messages`.
pub fn user_messages(data: &Value) -> &[Value] {
    commission_field(data, "user_messages")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return valid `reply_targets` from `tray_2_commission` or legacy top-level
/// `reply_targets`.
pub fn reply_targets(data: &Value) -> &[Value] {
    commission_field(data, "reply_targets")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return the peer/participant list, checking `tray_2_commission.peers`,
/// legacy `peers`, and legacy `participants`.
pub fn peers_or_participants(data: &Value) -> &[Value] {
    commission_field(data, "peers")
        .as_array()
        .or_else(|| commission_field(data, "participants").as_array())
        .or_else(|| data["peers"].as_array())
        .or_else(|| data["participants"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return the participation revision handle on a peer/participant entry:
/// `peer["participation"]` (4-tray) or `peer["reference"]` (legacy).
pub fn peer_participation_ref(peer: &Value) -> Option<&str> {
    peer["participation"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| peer["reference"].as_str().filter(|s| !s.is_empty()))
}

/// Return supplied `agreements` from `tray_2_commission` or legacy top-level
/// `agreements`.
pub fn agreements(data: &Value) -> &[Value] {
    commission_field(data, "agreements")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return supplied `outside_steps` from `tray_2_commission` or legacy
/// top-level `outside_steps`.
pub fn outside_steps(data: &Value) -> &Value {
    commission_field(data, "outside_steps")
}

/// Return supplied active `human_task_roles` from `tray_2_commission` or
/// legacy top-level `human_task_roles`.
pub fn human_task_roles(data: &Value) -> &[Value] {
    commission_field(data, "human_task_roles")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return supplied `your_relationship_notes` from `tray_2_commission` or
/// legacy top-level `your_relationship_notes`.
pub fn relationship_notes(data: &Value) -> &[Value] {
    commission_field(data, "your_relationship_notes")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return supplied `development` index view from `tray_2_commission` or
/// legacy top-level `development`.
pub fn development_view(data: &Value) -> &Value {
    commission_field(data, "development")
}

// ---------------------------------------------------------------------------
// Tray 3 (`tray_3_chosen_pages`) — persona-chosen pages
// ---------------------------------------------------------------------------

/// Return `tray_3_chosen_pages.selected_resources` (or legacy top-level
/// `selected_resources`), defaulting to an empty slice when absent.
pub fn selected_resources(data: &Value) -> &[Value] {
    data["tray_3_chosen_pages"]["selected_resources"]
        .as_array()
        .or_else(|| data["selected_resources"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

// ---------------------------------------------------------------------------
// `DecisionV4` + legacy decision maintenance accessors
// ---------------------------------------------------------------------------

/// Return the character-maintenance declaration from a decision JSON value:
/// - `DecisionV4` `detailed`: `decision.maintenance.character` (or transitional `persona`)
/// - `DecisionV4` `no_change`: `decision.maintenance`
/// - Legacy V1–V3: `decision.persona_maintenance`
pub fn decision_character_maintenance(decision: &Value) -> &Value {
    if let Some(maint) = decision.get("maintenance").filter(|v| !v.is_null()) {
        if let Some(sub) = maint
            .get("character")
            .or_else(|| maint.get("persona"))
            .filter(|v| !v.is_null())
        {
            return sub;
        }
        if let Some(sub) = maint
            .get("detailed")
            .and_then(|d| d.get("character").or_else(|| d.get("persona")))
            .filter(|v| !v.is_null())
        {
            return sub;
        }
        return maint;
    }
    &decision["persona_maintenance"]
}

/// Return the archive-maintenance declaration from a decision JSON value:
/// - `DecisionV4` `detailed`: `decision.maintenance.archive` (or transitional `asset`)
/// - `DecisionV4` `no_change`: `decision.maintenance`
/// - Legacy V1–V3: `decision.asset_maintenance`
pub fn decision_archive_maintenance(decision: &Value) -> &Value {
    if let Some(maint) = decision.get("maintenance").filter(|v| !v.is_null()) {
        if let Some(sub) = maint
            .get("archive")
            .or_else(|| maint.get("asset"))
            .filter(|v| !v.is_null())
        {
            return sub;
        }
        if let Some(sub) = maint
            .get("detailed")
            .and_then(|d| d.get("archive").or_else(|| d.get("asset")))
            .filter(|v| !v.is_null())
        {
            return sub;
        }
        return maint;
    }
    &decision["asset_maintenance"]
}

/// Return the `considered_experience` handle array from a decision JSON value,
/// checking `DecisionV4` (`maintenance.character.considered_experience`) first
/// and falling back to legacy top-level `considered_experience`.
pub fn decision_considered_experience(decision: &Value) -> &[Value] {
    decision_character_maintenance(decision)["considered_experience"]
        .as_array()
        .or_else(|| decision["considered_experience"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

// ---------------------------------------------------------------------------
// Reusable dual-path SQLite JSON snippet constants
// ---------------------------------------------------------------------------

/// SQLite boolean predicate verifying snapshot object `s.bytes` is valid JSON
/// and has neither `tray_4_receipt.context_recovery` nor legacy
/// `context_recovery` set. Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_CONTEXT_RECOVERY_NULL: &str = "(json_valid(CAST(s.bytes AS TEXT)) \
    AND json_extract(CAST(s.bytes AS TEXT),'$.data.tray_4_receipt.context_recovery') IS NULL \
    AND json_extract(CAST(s.bytes AS TEXT),'$.data.context_recovery') IS NULL)";

/// SQLite JSON array expression yielding `tray_2_commission.new_events` or
/// legacy `new_events` (always a valid JSON array, `'[]'` when absent or
/// non-JSON) for `json_each(...)`. Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_NEW_EVENTS_JSON: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.new_events')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.new_events') \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.new_events')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.new_events') \
    ELSE '[]' END)";

/// SQLite JSON array expression yielding `tray_3_chosen_pages.selected_resources`
/// or legacy `selected_resources` (always `'[]'` when absent or non-JSON) for
/// `json_each(...)`. Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_SELECTED_RESOURCES_JSON: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.tray_3_chosen_pages.selected_resources')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.tray_3_chosen_pages.selected_resources') \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.selected_resources')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.selected_resources') \
    ELSE '[]' END)";

/// SQLite integer boolean (`0` or `1`, never `NULL`) returning `1` iff
/// snapshot object `s.bytes` used a contextual weather basis under either
/// 4-tray (`tray_1_compass.basis == 'contextual'` / `compass.basis == 'contextual'`)
/// or legacy (`last_contextual_evaluation.outputs` is an object).
/// Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_CONTEXTUAL_BASIS: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) THEN (\
        json_extract(CAST(s.bytes AS TEXT),'$.data.tray_1_compass.basis') IS 'contextual' \
        OR json_extract(CAST(s.bytes AS TEXT),'$.data.compass.basis') IS 'contextual' \
        OR json_type(CAST(s.bytes AS TEXT),'$.data.last_contextual_evaluation.outputs') IS 'object') \
    ELSE 0 END)";

/// SQLite JSON array expression yielding `considered_experience` handles from
/// response object `reply.bytes` under `DecisionV4`
/// (`maintenance.character.considered_experience`), transitional
/// (`maintenance.persona.considered_experience`), or legacy top-level
/// (`considered_experience`). Always returns a valid JSON array (`'[]'` when
/// absent) for `json_each(...)`. Expects response `objects` table alias `reply`.
pub const SQL_DECISION_CONSIDERED_EXPERIENCE_JSON: &str = "(CASE \
    WHEN json_valid(CAST(reply.bytes AS TEXT)) AND json_type(CAST(reply.bytes AS TEXT),'$.maintenance.character.considered_experience')='array' \
        THEN json_extract(CAST(reply.bytes AS TEXT),'$.maintenance.character.considered_experience') \
    WHEN json_valid(CAST(reply.bytes AS TEXT)) AND json_type(CAST(reply.bytes AS TEXT),'$.maintenance.persona.considered_experience')='array' \
        THEN json_extract(CAST(reply.bytes AS TEXT),'$.maintenance.persona.considered_experience') \
    WHEN json_valid(CAST(reply.bytes AS TEXT)) AND json_type(CAST(reply.bytes AS TEXT),'$.considered_experience')='array' \
        THEN json_extract(CAST(reply.bytes AS TEXT),'$.considered_experience') \
    ELSE '[]' END)";

/// SQLite JSON array expression yielding `tray_2_commission.human_task_roles`
/// or legacy `human_task_roles` (always `'[]'` when absent or non-JSON) for
/// `json_each(...)`. Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_HUMAN_TASK_ROLES_JSON: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.human_task_roles')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.human_task_roles') \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.human_task_roles')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.human_task_roles') \
    ELSE '[]' END)";

/// SQLite expression extracting the pending-resume event handle from
/// `tray_2_commission.participation.pending_resume.event` or legacy
/// `participation.pending_resume.event` (or `NULL` when absent/invalid JSON).
/// Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_PENDING_RESUME_EVENT: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) THEN COALESCE(\
        json_extract(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.participation.pending_resume.event'),\
        json_extract(CAST(s.bytes AS TEXT),'$.data.participation.pending_resume.event')) \
    ELSE NULL END)";

/// SQLite JSON array expression yielding
/// `decision_continuity.before_action.evidence_then` from `tray_2_commission`
/// or legacy top-level `data` (always `'[]'` when absent or non-JSON) for
/// `json_each(...)`. Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_BEFORE_ACTION_EVIDENCE_JSON: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.decision_continuity.before_action.evidence_then')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.decision_continuity.before_action.evidence_then') \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.decision_continuity.before_action.evidence_then')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.decision_continuity.before_action.evidence_then') \
    ELSE '[]' END)";
