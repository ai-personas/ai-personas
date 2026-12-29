//! What a recipient may take from this particular delivery or outside request.
//! Later status changes do not re-issue files. A new field packet takes its
//! complete file set from the named delivery, not the first request.
use super::{correspondence, exact};
use crate::neural::{
    activity_sources::delivery, failure, issued_files::Edition, store, Result,
};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::Value;

pub struct Materials<'db>(pub(super) Selection<'db>);

pub(super) enum Selection<'db> {
    Delivery(Edition<'db>),
    Request {
        db: &'db Connection,
        record: store::Record,
        first: store::Record,
        origin: Option<Value>,
        linked: Vec<Edition<'db>>,
    },
}

enum Member<'a, 'db> {
    Issued(&'a Edition<'db>),
    Direct {
        db: &'db Connection,
        path: String,
        digest: String,
    },
}

pub struct File {
    pub path: String,
    pub digest: String,
    pub bytes: Vec<u8>,
}

impl<'db> Materials<'db> {
    pub fn open(db: &'db Connection, reference: &str) -> Result<Self> {
        if reference.starts_with("delivery:") {
            return Ok(Self(Selection::Delivery(Edition::open(db, reference)?)));
        }
        let record = exact(db, reference)?;
        let first = exact(db, &format!("human_request:{}@1", record.reference.id))?;
        let origin = correspondence::issued_origin(db, &record)?;
        let linked = match record.body.get("deliveries") {
            None | Some(Value::Null) => Vec::new(),
            Some(value) => Vec::<String>::deserialize(value)?,
        }
        .iter()
        .map(|r| Edition::open(db, r))
        .collect::<Result<_>>()?;
        Ok(Self(Selection::Request {
            db,
            record,
            first,
            origin,
            linked,
        }))
    }

    pub fn members(&self) -> Result<Vec<String>> {
        match self.record().body.get("artifacts") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(value) => Ok(Vec::deserialize(value)?),
        }
    }

    pub(super) fn record(&self) -> &store::Record {
        match &self.0 {
            Selection::Delivery(issue) => &issue.verified.issue.record,
            Selection::Request { record, .. } => record,
        }
    }

    fn member(&self, file: &str) -> Result<Member<'_, 'db>> {
        match &self.0 {
            Selection::Delivery(issue) => Ok(Member::Issued(issue)),
            Selection::Request {
                db,
                record,
                first,
                origin,
                linked,
            } => {
                let contains = |r: &store::Record| {
                    r.body["artifacts"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|v| v == file))
                };
                if !contains(record) {
                    return Err(failure(format!(
                        "{file} is not attached to {}",
                        record.reference.handle()
                    )));
                }
                if let Some(issue) = linked
                    .iter()
                    .find(|e| e.members().iter().any(|r| r == file))
                {
                    Ok(Member::Issued(issue))
                } else {
                    if !record.body["field_packet"].is_null() || !contains(first) {
                        return Err(failure(format!(
                            "{file} is not a verified attachment of this request"
                        )));
                    }
                    let seq = origin
                        .as_ref()
                        .and_then(|o| o["sequence"].as_i64())
                        .ok_or_else(|| {
                            failure("Cannot verify the original request’s issuing decision")
                        })?;
                    let source = delivery::content_before(db, file, first, seq)?;
                    Ok(Member::Direct {
                        db,
                        path: source.path,
                        digest: source.blob,
                    })
                }
            }
        }
    }

    /// Check the registered path and its original write without opening the file body.
    pub(super) fn path_at_issue(&self, file: &str) -> Result<String> {
        Ok(match self.member(file)? {
            Member::Issued(issue) => issue.source(file)?.path,
            Member::Direct { path, .. } => path,
        })
    }

    pub fn read(&self, file: &str) -> Result<File> {
        let (source, bytes) = match self.member(file)? {
            Member::Issued(issue) => issue.read(file, None)?,
            Member::Direct { db, path, digest } => {
                let bytes = store::bytes(db, &digest)?;
                return Ok(File {
                    path,
                    digest,
                    bytes,
                });
            }
        };
        Ok(File {
            path: source.path,
            digest: source.sha256,
            bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_request_handles_null_deliveries_and_defers_origin_check_to_direct_branch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "human_request",
                "hr-legacy-null",
                0,
                &json!({
                    "work": "w1",
                    "requester": "alice",
                    "title": "Legacy request",
                    "action": "Inspect",
                    "state": "open",
                    "claimed_by": null,
                    "deliveries": null,
                    "artifacts": null
                }),
                None,
            )?;
            store::write(
                tx,
                "human_request",
                "hr-legacy-direct",
                0,
                &json!({
                    "work": "w1",
                    "requester": "alice",
                    "title": "Legacy direct",
                    "action": "Inspect file",
                    "state": "open",
                    "claimed_by": null,
                    "deliveries": null,
                    "artifacts": ["asset:a-direct@1"]
                }),
                None,
            )?;
            Ok(())
        })
        .expect("create store");

        let null_mat =
            Materials::open(&store.db, "human_request:hr-legacy-null@1").expect("open null legacy");
        assert!(
            null_mat.members().expect("members").is_empty(),
            "null artifacts must yield empty members without crashing"
        );

        let direct_mat = Materials::open(&store.db, "human_request:hr-legacy-direct@1")
            .expect("open direct legacy");
        assert_eq!(
            direct_mat.members().expect("members"),
            vec!["asset:a-direct@1".to_owned()]
        );

        // Unattached file fails with attachment error BEFORE checking origin.
        let unattached_err = direct_mat
            .path_at_issue("asset:not-attached@1")
            .expect_err("unattached file must fail")
            .to_string();
        assert!(
            unattached_err.contains("is not attached"),
            "expected attachment check before origin check, got: {unattached_err}"
        );

        // Direct attachment without origin fails cleanly inside direct branch.
        let direct_err = direct_mat
            .path_at_issue("asset:a-direct@1")
            .expect_err("direct attachment without origin must fail")
            .to_string();
        assert!(
            direct_err.contains("issuing decision"),
            "expected origin error in direct branch, got: {direct_err}"
        );
    }
}
