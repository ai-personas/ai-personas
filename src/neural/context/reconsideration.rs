//! Resupplied operator messages from current Tray 2 (`user_messages`) or
//! legacy `decision_continuity` frames.
use super::Snapshot;
use crate::neural::tray;
use serde_json::Value;

fn addressed(record: &Value, actor: &str, work: &str) -> bool {
    matches!(record["kind"].as_str(), Some("user_message" | "explicit_resume"))
        && record["work"] == work
        && (record["target"] == actor || record["target"] == "*")
        && record["invocation"].is_null()
        && record["source"].is_string()
        && record["body"].is_object()
}

/// A resupplied envelope, not a fresh inbox event or a read of any attached
/// document. A mere reply address is deliberately insufficient here.
pub(in crate::neural) fn operator_messages(s: &Snapshot) -> impl Iterator<Item = (&str, &Value)> {
    let recovering = tray::has_context_recovery(&s.data);
    let continuity = tray::decision_continuity(&s.data);
    // Historical receipts bind the old wait-only frame under its original name.
    let legacy = continuity
        .get("unfinished_choice")
        .or_else(|| continuity.get("reconsider_wait"))
        .and_then(|frame| frame["earlier_operator_messages"].as_array())
        .into_iter()
        .flatten()
        .filter(move |record| !recovering && addressed(record, &s.actor, &s.work))
        .filter_map(|record| Some((record["reference"].as_str()?, record)));
    let current = tray::user_messages(&s.data)
        .iter()
        .filter(move |record| {
            !recovering
                && record["body_not_supplied"] != true
                && (addressed(record, &s.actor, &s.work)
                    || (record["experience"].is_string() && record["text"].is_string()))
        })
        .filter_map(|record| {
            let address = record["reference"]
                .as_str()
                .or_else(|| record["experience"].as_str())?;
            Some((address, record))
        });
    legacy.chain(current)
}

pub(in crate::neural) fn operator_observation<'a>(s: &'a Snapshot, r: &str) -> Option<&'a Value> {
    operator_messages(s).find_map(|(address, record)| (address == r).then_some(record))
}
