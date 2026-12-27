//! Indexed persona runtime. Reuses the application's direct model transport and
//! host executors; history is immutable and never part of a mutable state blob.
pub mod cli;
mod connection;
pub use connection::auto_bind_logged_in_subscription;
pub mod commands;
pub mod accounting;
pub mod live;
pub mod footprint;
pub mod geometry;
pub mod html_print;
mod archive;
mod assessment;
pub use assessment::inspect as replay_input;
pub mod asset_feedback;
pub mod asset_history;
pub mod delivery_feedback;
pub mod delivery_export;
mod image_inputs;
pub mod issued_files;
pub mod issued_zip;
pub(crate) mod pdf_evidence;
pub mod activity_requests;
pub mod activity_tree;
pub mod activity_sources;
mod accepted_choice;
mod peer_timing;
mod peer_wait;
pub mod package_review;
pub mod relationships;
mod character;
pub mod character_paths;
pub mod revision_uses;
pub mod provider_evidence;
pub mod platform_key;
mod experience;
mod handoff;
pub mod human_requests;
pub mod input_files;
pub mod bootstrap;
pub mod briefs;
pub mod visual_history;
pub mod intake;
pub mod membership;
pub mod task_roles;
pub mod agreements;
pub mod development;
pub mod evolution;
pub mod homeostasis;
pub mod tunnel_manager;
pub mod web_handoff;
pub mod question_history;
pub mod discovery;
pub mod context;
pub mod controls;
pub mod mcp_gateway;
pub mod workcell;
pub mod workspace;
pub mod web;
pub mod web_browse;
pub mod web_search;
pub mod operations;
pub mod protocol;
pub mod recovery;
pub mod runner;
pub mod store;
pub mod tools;
pub mod tray;
pub mod manifest;
pub mod adoption;
pub mod vault;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
pub fn failure(message: impl Into<String>) -> Error {
    std::io::Error::other(message.into()).into()
}
pub fn now() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}
pub fn id(prefix: &str) -> Result<String> {
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes).map_err(|e| failure(e.to_string()))?;
    Ok(format!("{prefix}-{}", hex::encode(bytes)))
}

/// Serialize a JSON object with keys emitted in `order`.
///
/// When `strict` is `true`, unknown, duplicate, or omitted keys return an error.
/// When `strict` is `false`, unknown/duplicate keys in `order` are skipped and
/// any remaining keys are appended in deterministic lexical order.
pub(crate) fn serialize_ordered_json(
    data: &serde_json::Map<String, serde_json::Value>,
    order: &[&str],
    strict: bool,
) -> Result<String> {
    use serde::ser::SerializeMap;
    let mut remaining: std::collections::BTreeMap<&str, &serde_json::Value> =
        data.iter().map(|(k, v)| (k.as_str(), v)).collect();
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::new(&mut bytes);
    let mut map = serde::Serializer::serialize_map(&mut serializer, Some(data.len()))?;
    for &name in order {
        match remaining.remove(name) {
            Some(val) => map.serialize_entry(name, val)?,
            None if strict => {
                return Err(failure(
                    "ordered JSON field list has an unknown or duplicate field",
                ));
            }
            None => {}
        }
    }
    if !remaining.is_empty() {
        if strict {
            return Err(failure("ordered JSON field list omits fields"));
        }
        for (key, val) in remaining {
            map.serialize_entry(key, val)?;
        }
    }
    map.end()?;
    Ok(String::from_utf8(bytes)?)
}

/// Return `true` iff `s` is a 64-character lowercase ASCII hexadecimal SHA-256 digest.
pub(crate) fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}