//! Canonical, single-source-of-truth 4-tray `Snapshot.data` and `DecisionV4`
//! JSON accessors plus reusable SQLite JSON expressions.

use serde_json::{Map, Value};

// ---------------------------------------------------------------------------
// Tray 4 (`tray_4_receipt`) — recovery manifests, image audit, prefix bytes
// ---------------------------------------------------------------------------

/// Return the active context-recovery manifest from
/// `tray_4_receipt.context_recovery`, or `&Value::Null` when absent.
pub fn context_recovery(data: &Value) -> &Value {
    &data["tray_4_receipt"]["context_recovery"]
}

/// Return the active output-recovery manifest from
/// `tray_4_receipt.output_recovery`, or `&Value::Null` when absent.
pub fn output_recovery(data: &Value) -> &Value {
    &data["tray_4_receipt"]["output_recovery"]
}

/// Return `true` iff `data` carries a non-null context-recovery manifest.
pub fn has_context_recovery(data: &Value) -> bool {
    !context_recovery(data).is_null()
}

/// Return the ordered image accounting entries from `tray_4_receipt.images`.
pub fn receipt_images(data: &Value) -> &[Value] {
    data["tray_4_receipt"]["images"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return the recorded developer/system prefix byte count from
/// `tray_4_receipt.developer_prefix_bytes`.
pub fn developer_prefix_bytes(data: &Value) -> Option<u64> {
    data["tray_4_receipt"]["developer_prefix_bytes"].as_u64()
}

// ---------------------------------------------------------------------------
// Tray 1 (`tray_1_compass`) — character compass & weather basis
// ---------------------------------------------------------------------------

/// Return the `tray_1_compass` object when present as a JSON object.
pub fn compass(data: &Value) -> Option<&Value> {
    data.get("tray_1_compass").filter(|v| v.is_object())
}

/// Return `true` iff the supplied inclinations came from a contextual weather
/// evaluation (`tray_1_compass.basis == "contextual"`).
pub fn is_contextual_basis(data: &Value) -> bool {
    compass(data)
        .and_then(|c| c["basis"].as_str())
        .is_some_and(|b| b == "contextual")
}

/// Return the exact retained evaluation reference supplied to the decision:
/// `tray_1_compass.weather.reference` when `basis == "contextual"`.
pub fn evaluation_reference(data: &Value) -> Option<&str> {
    compass(data)
        .filter(|&c| c["basis"].as_str() == Some("contextual"))
        .and_then(|c| c["weather"]["reference"].as_str())
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// Tray 2 (`tray_2_commission`) — commission, inbox, peers, continuity
// ---------------------------------------------------------------------------

/// Return the `tray_2_commission` JSON object map when present.
pub fn commission(data: &Value) -> Option<&Map<String, Value>> {
    data.get("tray_2_commission").and_then(Value::as_object)
}

/// Look up `key` inside `tray_2_commission`, falling back to `shared_commission`,
/// returning `&Value::Null` when absent from both.
pub fn commission_field<'a>(data: &'a Value, key: &str) -> &'a Value {
    data.get("tray_2_commission")
        .and_then(|t| t.get(key))
        .or_else(|| data.get("shared_commission").and_then(|s| s.get(key)))
        .unwrap_or(&Value::Null)
}

/// Return `tray_2_commission.new_events` as an optional slice, distinguishing
/// a missing register from an empty array.
pub fn new_events_opt(data: &Value) -> Option<&[Value]> {
    data["tray_2_commission"]["new_events"]
        .as_array()
        .map(Vec::as_slice)
}

/// Return `tray_2_commission.new_events`, defaulting to an empty slice when absent.
pub fn new_events(data: &Value) -> &[Value] {
    new_events_opt(data).unwrap_or(&[])
}

/// Return the supplied `participation` object from `tray_2_commission`.
pub fn participation(data: &Value) -> &Value {
    commission_field(data, "participation")
}

/// Return the supplied `decision_continuity` object from `tray_2_commission`.
pub fn decision_continuity(data: &Value) -> &Value {
    commission_field(data, "decision_continuity")
}

/// Return the non-empty prior handoff `working_note` from `tray_2_commission.working_note`.
pub fn working_note(data: &Value) -> Option<&str> {
    commission_field(data, "working_note")
        .as_str()
        .filter(|s| !s.is_empty())
}

/// Return controlling `user_messages` from `tray_2_commission`.
pub fn user_messages(data: &Value) -> &[Value] {
    commission_field(data, "user_messages")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return valid `reply_targets` from `tray_2_commission`.
pub fn reply_targets(data: &Value) -> &[Value] {
    commission_field(data, "reply_targets")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return the peer list from `tray_2_commission.peers`.
pub fn peers_or_participants(data: &Value) -> &[Value] {
    commission_field(data, "peers")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return the participation revision handle `peer["participation"]`.
pub fn peer_participation_ref(peer: &Value) -> Option<&str> {
    peer["participation"].as_str().filter(|s| !s.is_empty())
}

/// Return supplied `agreements` from `tray_2_commission`.
pub fn agreements(data: &Value) -> &[Value] {
    commission_field(data, "agreements")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return supplied `outside_steps` from `tray_2_commission`.
pub fn outside_steps(data: &Value) -> &Value {
    commission_field(data, "outside_steps")
}

/// Return supplied active `human_task_roles` from `tray_2_commission`.
pub fn human_task_roles(data: &Value) -> &[Value] {
    commission_field(data, "human_task_roles")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return supplied `your_relationship_notes` from `tray_2_commission`.
pub fn relationship_notes(data: &Value) -> &[Value] {
    commission_field(data, "your_relationship_notes")
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Return supplied `development` index view from `tray_2_commission`.
pub fn development_view(data: &Value) -> &Value {
    commission_field(data, "development")
}

// ---------------------------------------------------------------------------
// Tray 3 (`tray_3_chosen_pages`) — persona-chosen pages
// ---------------------------------------------------------------------------

/// Return `tray_3_chosen_pages.selected_resources`, defaulting to an empty slice when absent.
pub fn selected_resources(data: &Value) -> &[Value] {
    data["tray_3_chosen_pages"]["selected_resources"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

// ---------------------------------------------------------------------------
// `DecisionV4` maintenance accessors
// ---------------------------------------------------------------------------

/// Return the character-maintenance declaration from a `DecisionV4` JSON value:
/// - `detailed`: `decision.maintenance.character`
/// - `no_change`: `decision.maintenance`
pub fn decision_character_maintenance(decision: &Value) -> &Value {
    let maint = &decision["maintenance"];
    if let Some(character) = maint.get("character").filter(|v| !v.is_null()) {
        character
    } else {
        maint
    }
}

/// Return the `considered_experience` handle array from `DecisionV4`
/// (`maintenance.character.considered_experience`).
pub fn decision_considered_experience(decision: &Value) -> &[Value] {
    decision_character_maintenance(decision)["considered_experience"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

// ---------------------------------------------------------------------------
// Reusable SQLite JSON snippet constants
// ---------------------------------------------------------------------------

/// SQLite boolean predicate verifying snapshot object `s.bytes` is valid JSON
/// and has `tray_4_receipt.context_recovery` unset. Expects snapshot `objects`
/// table alias `s`.
pub const SQL_SNAP_CONTEXT_RECOVERY_NULL: &str = "(json_valid(CAST(s.bytes AS TEXT)) \
    AND json_extract(CAST(s.bytes AS TEXT),'$.data.tray_4_receipt.context_recovery') IS NULL)";

/// SQLite JSON array expression yielding `tray_2_commission.new_events`
/// (always `'[]'` when absent or non-JSON) for `json_each(...)`.
/// Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_NEW_EVENTS_JSON: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.new_events')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.new_events') \
    ELSE '[]' END)";

/// SQLite JSON array expression yielding `tray_3_chosen_pages.selected_resources`
/// (always `'[]'` when absent or non-JSON) for `json_each(...)`.
/// Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_SELECTED_RESOURCES_JSON: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.tray_3_chosen_pages.selected_resources')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.tray_3_chosen_pages.selected_resources') \
    ELSE '[]' END)";

/// SQLite integer boolean (`0` or `1`, never `NULL`) returning `1` iff
/// snapshot object `s.bytes` used a contextual weather basis
/// (`tray_1_compass.basis == 'contextual'`).
/// Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_CONTEXTUAL_BASIS: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) THEN (\
        json_extract(CAST(s.bytes AS TEXT),'$.data.tray_1_compass.basis') IS 'contextual') \
    ELSE 0 END)";

/// SQLite JSON array expression yielding `considered_experience` handles from
/// response object `reply.bytes` under `DecisionV4`
/// (`maintenance.character.considered_experience`). Always returns a valid JSON
/// array (`'[]'` when absent) for `json_each(...)`. Expects response `objects`
/// table alias `reply`.
pub const SQL_DECISION_CONSIDERED_EXPERIENCE_JSON: &str = "(CASE \
    WHEN json_valid(CAST(reply.bytes AS TEXT)) AND json_type(CAST(reply.bytes AS TEXT),'$.maintenance.character.considered_experience')='array' \
        THEN json_extract(CAST(reply.bytes AS TEXT),'$.maintenance.character.considered_experience') \
    ELSE '[]' END)";

/// SQLite JSON array expression yielding `human_task_roles` from either
/// `tray_2_commission` or `shared_commission` (always `'[]'` when absent or non-JSON)
/// for `json_each(...)`. Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_HUMAN_TASK_ROLES_JSON: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.human_task_roles')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.human_task_roles') \
    WHEN json_valid(CAST(s.bytes AS TEXT)) AND json_type(CAST(s.bytes AS TEXT),'$.data.shared_commission.human_task_roles')='array' \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.shared_commission.human_task_roles') \
    ELSE '[]' END)";

/// SQLite expression extracting the pending-resume event handle from
/// `tray_2_commission.participation.pending_resume.event` (or `NULL` when
/// absent/invalid JSON). Expects snapshot `objects` table alias `s`.
pub const SQL_SNAP_PENDING_RESUME_EVENT: &str = "(CASE \
    WHEN json_valid(CAST(s.bytes AS TEXT)) \
        THEN json_extract(CAST(s.bytes AS TEXT),'$.data.tray_2_commission.participation.pending_resume.event') \
    ELSE NULL END)";
