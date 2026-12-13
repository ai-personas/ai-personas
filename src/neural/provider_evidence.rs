//! Keep provider output items available to local verifiers outside the resource catalogue.
use super::{character, context::Snapshot, failure, store, Result};
use crate::{provider, store::sha256_bytes};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const PROVIDER_OUTPUT_ZSTD_MAGIC: &[u8; 8] = b"\0AIPZST1";

pub(super) struct Accepted {
    pub input_digest: String,
    pub receipt_digest: String,
    pub snapshot: Snapshot,
    pub response: Value,
    pub binding: &'static str,
}

pub(super) fn accepted(
    db: &Connection,
    owner: &str,
    call: &str,
    verify_input: bool,
) -> Result<Accepted> {
    let (work,source,reply,receipt):(String,String,String,String)=db.query_row(
        "SELECT work,snapshot,response,receipt FROM invocations WHERE id=?1 AND actor=?2 AND state='accepted'",
        params![call,owner],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))?;
    let snapshot: Snapshot = store::object(db, &source)?;
    let bytes = store::bytes(db, &reply)?;
    let response: Value = serde_json::from_slice(&bytes)?;
    let attempt: Value = store::object(db, &receipt)?;
    if snapshot.actor != owner
        || snapshot.work != work
        || snapshot.invocation != call
        || response["invocation"] != call
        || attempt["audit"]["invocation_id"] != call
        || attempt["response_completed"] != true
    {
        return Err(failure(
            "Decision identity differs from its completed provider call",
        ));
    }
    if verify_input {
        character::verify_input(db, &snapshot, call, &attempt)?;
    }
    let mut binding = "accepted_record";
    if snapshot.development_version >= 3 || store::head(db, "provider_completion", call)?.is_some()
    {
        store::verify_completion(
            db,
            call,
            owner,
            &work,
            &source,
            &reply,
            &receipt,
            "responded",
        )?;
        binding = "provider_completion";
    }
    if check_final(db, &receipt, &attempt, &bytes)? { binding = "provider_output"; }
    Ok(Accepted {
        input_digest: source,
        receipt_digest: receipt,
        snapshot,
        response,
        binding,
    })
}

/// Verify a retained reply without interpreting it as a decision: it may be
/// waiting for adoption, canceled, interrupted after completion, or rejected.
/// A malformed final can itself be the reason adoption failed; keep its bytes.
/// The runtime's rejection notice, if any, must be the only event from the call.
pub(super) fn unadopted_reply(
    db: &Connection,
    input: &Snapshot,
    [source, reply, receipt]: [&str; 3],
    disposition: &str,
    rejection: Option<i64>,
) -> Result<(Vec<u8>, &'static str)> {
    let call = &input.invocation;
    let untouched: bool = db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM outbox WHERE invocation=?1)
         AND NOT EXISTS(SELECT 1 FROM events WHERE invocation=?1 AND seq IS NOT ?2)
         AND NOT EXISTS(SELECT 1 FROM heads WHERE kind='decision_effects' AND id=?1)
         AND NOT EXISTS(SELECT 1 FROM versions WHERE kind='decision_effects' AND id=?1)
         AND NOT EXISTS(SELECT 1 FROM versions WHERE invocation=?1 AND NOT
             (kind IN ('provider_completion','character_use') AND id=?1 AND revision=1))",
        params![call, rejection], |r| r.get(0),
    )?;
    if !untouched {
        return Err(failure("This call has records inconsistent with an unadopted response"));
    }
    store::verify_completion(db, call, &input.actor, &input.work, source, reply, receipt, disposition)?;
    let attempt: Value = store::object(db, receipt)?;
    character::verify_input(db, input, call, &attempt)?;
    let bytes = store::bytes(db, reply)?;
    let matched = check_final(db, receipt, &attempt, &bytes)?;
    Ok((bytes, if matched { "provider_output" } else { "provider_completion" }))
}

/// A provider need not report a separately identifiable final. But if the
/// receipt commits to stored output items, verify them before adopting any
/// effects, using the same comparison as the historical decision reader.
pub(super) fn check_final(db: &Connection, id: &str, receipt: &Value, response: &[u8]) -> Result<bool> {
    match final_matches(db, id, receipt, response)? {
        Some(false) => Err(failure("The decision differs from the provider’s retained final output")),
        matched => Ok(matched == Some(true)),
    }
}

fn take_items(receipt: &mut Value) -> Result<Option<(String, Vec<u8>)>> {
    let Some(items) = receipt
        .as_object_mut()
        .and_then(|r| r.remove("private_output_items"))
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    let summary = provider::retained_output_metadata(&items)
        .ok_or_else(|| failure("Invalid retained provider output metadata"))?;
    let bytes = serde_json::to_vec(&items)?;
    let digest = sha256_bytes(&bytes);
    receipt["output_items"] = summary;
    receipt["output_items_sha256"] = json!(digest);
    Ok(Some((digest, bytes)))
}

/// The caller writes the invocation and this evidence in the same SQLite transaction.
pub(super) fn save(db: &Connection, attempt: &provider::AttemptReceipt) -> Result<String> {
    if attempt.private_output_items.is_none() {
        return store::put(db, attempt);
    }
    let mut public = serde_json::to_value(attempt)?;
    let (digest, bytes) =
        take_items(&mut public)?.ok_or_else(|| failure("Missing returned provider items"))?;
    let receipt = store::put(db, &public)?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS provider_outputs(
        receipt TEXT PRIMARY KEY REFERENCES objects(digest),digest TEXT NOT NULL,bytes BLOB NOT NULL)")?;
    let stored_bytes: std::borrow::Cow<'_, [u8]> = if bytes.len() >= 128 {
        if let Ok(comp) = zstd::bulk::compress(&bytes, 3) {
            if comp.len() + 16 < bytes.len() {
                let mut framed = Vec::with_capacity(16 + comp.len());
                framed.extend_from_slice(PROVIDER_OUTPUT_ZSTD_MAGIC);
                framed.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                framed.extend_from_slice(&comp);
                std::borrow::Cow::Owned(framed)
            } else {
                std::borrow::Cow::Borrowed(&bytes)
            }
        } else {
            std::borrow::Cow::Borrowed(&bytes)
        }
    } else {
        std::borrow::Cow::Borrowed(&bytes)
    };
    db.execute(
        "INSERT OR IGNORE INTO provider_outputs(receipt,digest,bytes) VALUES(?1,?2,?3)",
        params![receipt, digest, stored_bytes.as_ref()],
    )?;
    Ok(receipt)
}

fn verified(public: &Value, digest: &str, bytes: &[u8]) -> Result<Value> {
    let decoded_cow: std::borrow::Cow<'_, [u8]> = if bytes.starts_with(PROVIDER_OUTPUT_ZSTD_MAGIC) {
        if bytes.len() < 16 {
            return Err(failure("Corrupt compressed provider output header"));
        }
        let raw_len = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let cap = usize::try_from(raw_len)
            .ok()
            .filter(|&n| n <= 128 * 1024 * 1024)
            .ok_or_else(|| failure("Compressed provider output exceeds size bound"))?;
        let raw = zstd::bulk::decompress(&bytes[16..], cap)
            .map_err(|e| failure(format!("Compressed provider output corrupt: {e}")))?;
        if raw.len() != cap {
            return Err(failure("Compressed provider output length mismatch"));
        }
        std::borrow::Cow::Owned(raw)
    } else {
        std::borrow::Cow::Borrowed(bytes)
    };
    let raw_bytes = decoded_cow.as_ref();
    if public["output_items_sha256"] != digest || sha256_bytes(raw_bytes) != digest {
        return Err(failure("Retained provider output differs from its receipt"));
    }
    let items: Value = serde_json::from_slice(raw_bytes)?;
    if !provider::retained_output_metadata_matches(&items, &public["output_items"]) {
        return Err(failure(
            "Retained provider output summary differs from its receipt",
        ));
    }
    Ok(items)
}

pub(super) fn final_matches(
    db: &Connection,
    id: &str,
    receipt: &Value,
    response: &[u8],
) -> Result<Option<bool>> {
    let profile = receipt["audit"]["transport_profile"]
        .as_str()
        .unwrap_or_default();
    if receipt.get("output_items_sha256").is_some() {
        let (digest, bytes): (String, Vec<u8>) = db.query_row(
            "SELECT digest,bytes FROM provider_outputs WHERE receipt=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or_else(|| failure("Missing retained final provider output for this decision"))?;
        let items = verified(receipt, &digest, &bytes)?;
        return Ok(provider::retained_decision_matches(
            &items, response, profile,
        ));
    }
    Ok(receipt
        .get("private_output_items")
        .filter(|v| !v.is_null())
        .and_then(|items| provider::retained_decision_matches(items, response, profile)))
}

/// A receipt retained in the older inline representation can still be opened as
/// structured metadata. An ordinary artifact containing similar words keeps its bytes.
pub fn historical_view(db: &Connection, digest: &str, bytes: &[u8]) -> Result<Option<Value>> {
    if bytes.first() != Some(&b'{')
        || !std::str::from_utf8(bytes).is_ok_and(|s| s.contains("\"private_output_items\""))
    {
        return Ok(None);
    }
    let Ok(mut body) = serde_json::from_slice::<Value>(bytes) else {
        return Ok(None);
    };
    if !body["private_output_items"].is_object() || !body["audit"]["invocation_id"].is_string() {
        return Ok(None);
    }
    let is_receipt: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM invocations WHERE receipt=?1)",
        [digest],
        |r| r.get(0),
    )?;
    if !is_receipt {
        return Ok(None);
    }
    take_items(&mut body)?;
    Ok(Some(body))
}

pub(super) fn resource_bytes(db: &Connection, digest: &str) -> Result<Vec<u8>> {
    let bytes = store::bytes(db, digest)?;
    if historical_view(db, digest, &bytes)?.is_some() {
        return Err(failure(
            "Use asset.read to inspect the public metadata of this historical provider receipt",
        ));
    }
    Ok(bytes)
}

fn table_exists(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_outputs')",
        [],
        |r| r.get(0),
    )?)
}

pub(super) fn storage(db: &Connection) -> Result<Value> {
    let counts = if table_exists(db)? {
        db.query_row(
            "SELECT count(*),coalesce(sum(length(bytes)),0) FROM provider_outputs",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?
    } else {
        (0, 0)
    };
    Ok(json!({"receipts":counts.0,"payload_bytes":counts.1}))
}

pub(super) fn archive_check(db: &Connection) -> Result<()> {
    let has = table_exists(db)?;
    let owned = "FROM invocations i JOIN objects o ON o.digest=i.receipt WHERE json_type(CAST(o.bytes AS TEXT),'$.output_items_sha256')='text'";
    let missing_sql = if has {
        format!("SELECT EXISTS(SELECT 1 {owned} AND NOT EXISTS(SELECT 1 FROM provider_outputs p WHERE p.receipt=i.receipt))")
    } else {
        format!("SELECT EXISTS(SELECT 1 {owned})")
    };
    if db.query_row(&missing_sql, [], |r| r.get::<_, bool>(0))? {
        return Err(failure("Archive is missing retained provider output"));
    }
    if has {
        let mut stmt=db.prepare("SELECT p.digest,p.bytes,o.bytes FROM provider_outputs p JOIN objects o ON o.digest=p.receipt")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let public = serde_json::from_slice(row.get_ref(2)?.as_blob()?)?;
            verified(
                &public,
                row.get_ref(0)?.as_str()?,
                row.get_ref(1)?.as_blob()?,
            )?;
        }
    }
    Ok(())
}
