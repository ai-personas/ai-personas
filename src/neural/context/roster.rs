//! A colleague's outgoing note can be supplied in full on the shared work
//! roster without its event becoming part of the reader's private inbox.
use super::Snapshot;
use crate::neural::{character, provider_evidence, store, tray, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

/// Compare the *body*, its explicit source slot and the original outgoing
/// publication. A handle in prose, a parent link or an attachment is not this
/// observation. If two people posted identical bytes this identifies one
/// witnessing slot; it does not claim the object has only one author.
pub(in crate::neural) fn shown<'a>(
    db: &Connection,
    input: &'a Snapshot,
    reference: &str,
) -> Option<(Value, &'a Value)> {
    let digest = reference.strip_prefix("object:")?;
    if input.model.is_none() {
        return None;
    }
    for person in tray::peers_or_participants(&input.data) {
        let note = &person["latest_user_communication"];
        let (Some(author), Some(seq)) = (person["persona"].as_str(), note["event"].as_i64()) else {
            continue;
        };
        let note_author = note["peer_author"]
            .as_str()
            .or_else(|| note["author"].as_str());
        if author == input.actor
            || note_author != Some(author)
            || note["reference"] != reference
            || seq <= 0
            || seq > input.observation_through.unwrap_or(input.cursor)
        {
            continue;
        }
        let has_record = note["record"]["text"].is_string() && note["body_not_supplied"] != true;
        let has_preview = note["preview"].is_string();
        if !has_record && !has_preview {
            continue;
        }
        // Fast path for legacy full-record snapshots whose `note["record"]` matches `e.body` verbatim.
        if has_record
            && crate::neural::live::roster_publication(db, seq, &input.work, author, note)
                .unwrap_or(false)
        {
            let basis = json!({"event":seq,"author":author,"target":"user","kind":note["kind"],"work":input.work,
                "shown_to":input.actor,"input_call":input.invocation});
            return Some((basis, &note["record"]));
        }
        // Sanitized records (with `"operational_persona"` stripped) and bounded `<= 240 B`
        // previews still name the exact outgoing publication `object:<digest>`; verify the
        // roster card against the stored publication and authenticate via `live::roster_publication`.
        let Ok(raw_record) = store::object::<Value>(db, digest) else {
            continue;
        };
        let Some(raw_text) = raw_record["text"].as_str() else {
            continue;
        };
        let card_matches_body = if has_record {
            let mut stripped = raw_record.clone();
            if let Some(obj) = stripped.as_object_mut() {
                obj.remove("operational_persona");
            }
            note["record"] == stripped
        } else if let Some(preview) = note["preview"].as_str() {
            let (expected_bytes_preview, _) = super::single_line_preview_bytes(raw_text, 240);
            let (expected_char_preview, _) = super::single_line_preview(raw_text, 160);
            preview == expected_bytes_preview
                || preview == expected_char_preview
                || raw_text.starts_with(preview.trim_end_matches("..."))
        } else {
            false
        };
        if !card_matches_body {
            continue;
        }
        let canonical_card = json!({
            "author": author,
            "kind": note["kind"],
            "created": note["created"],
            "reference": note["reference"],
            "record": raw_record,
        });
        if crate::neural::live::roster_publication(db, seq, &input.work, author, &canonical_card)
            .unwrap_or(false)
        {
            let basis = json!({"event":seq,"author":author,"target":"user","kind":note["kind"],"work":input.work,
                "shown_to":input.actor,"input_call":input.invocation});
            let shown_body = if has_record { &note["record"] } else { note };
            return Some((basis, shown_body));
        }
    }
    None
}

/// Called only for an otherwise unavailable raw object. Narrow discovery by
/// actual outgoing publication, work, reader and digest. Do not authorize a
/// prepared input, or infer exposure from membership or the roster *now*.
/// One independently verifiable completed input is sufficient, including a
/// returned choice whose operations weren't (or haven't yet been) adopted.
pub(super) fn witness(
    db: &Connection,
    actor: &str,
    work: &str,
    reference: &str,
) -> Result<Option<Value>> {
    // Walk newest inputs first; don't sort all matching snapshots before checking one.
    let mut q = db.prepare_cached("SELECT i.id,i.snapshot,i.response,i.receipt FROM invocations i NOT INDEXED
        JOIN objects s ON s.digest=i.snapshot WHERE i.actor=?1 AND i.work=?2 AND i.state IN ('responded','accepted','rejected')
        AND i.receipt IS NOT NULL AND i.response IS NOT NULL AND instr(s.bytes,CAST(?3 AS BLOB))>0 ORDER BY i.rowid DESC")?;
    let mut rows = q.query(params![actor, work, reference])?;
    while let Some(row) = rows.next()? {
        let call = row.get_ref(0)?.as_str()?;
        let source = row.get_ref(1)?.as_str()?;
        let reply = row.get_ref(2)?.as_str()?;
        let receipt = row.get_ref(3)?.as_str()?;
        let confirm = || -> Result<Option<Value>> {
            let s: Snapshot = store::object(db, source)?;
            if s.actor != actor || s.work != work || s.invocation != call {
                return Ok(None);
            }
            let Some((basis, _)) = shown(db, &s, reference) else {
                return Ok(None);
            };
            store::verify_completion(db, call, actor, work, source, reply, receipt, "responded")?;
            let attempt = store::object(db, receipt)?;
            character::verify_input(db, &s, call, &attempt)?;
            provider_evidence::check_final(db, receipt, &attempt, &store::bytes(db, reply)?)?;
            Ok(Some(basis))
        };
        // A broken candidate proves nothing, but need not hide a different
        // intact observation. Don't disclose another person's store contents.
        if let Ok(Some(basis)) = confirm() {
            return Ok(Some(basis));
        }
    }
    Ok(None)
}
