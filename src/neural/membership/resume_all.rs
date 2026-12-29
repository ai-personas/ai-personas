//! One human confirmation, ordinary addressed decision requests. Never widen a
//! reviewed group or turn an operator request into a new persona continuation.
use super::{decision_in_flight, request_resume, resume_block};
use crate::neural::{
    failure,
    protocol::{Continuation, Participation},
    store::{self, Reference},
    Result,
};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Serialize)]
pub struct Member {
    pub persona: String,
    pub participation: Reference,
    pub continuation: Continuation,
}

#[derive(Serialize)]
pub struct ResumePlan {
    pub brief: Reference,
    pub members: Vec<Member>,
    pub other_participants: usize,
    pub fingerprint: String,
}

impl ResumePlan {
    /// Read-only preview; opening the dialog cannot grant scheduling authority.
    pub fn inspect(root: &Path, work: &str) -> Result<Self> {
        let db = store::open_inspection(root)?;
        Self::at(&db, work)
    }

    fn at(db: &Connection, work: &str) -> Result<Self> {
        let activity = store::open_activity(db, work)?;
        if activity.body["id"] != work || activity.body["phase"] != "open" {
            return Err(failure("Choose an open activity to resume."));
        }
        current_edition(db, &activity.reference)?;
        let mut members = Vec::new();
        let mut other_participants = 0;
        // Participation IDs are scoped to the activity. Include identities
        // with a missing head rather than reporting them as nonparticipants.
        let prefix = format!("{work}/");
        let upper = format!("{work}0");
        let part_ids: Vec<String> = {
            let mut ids = db.prepare_cached(
                "SELECT id FROM versions WHERE kind='participation' AND id>=?1 AND id<?2
                UNION SELECT id FROM heads WHERE kind='participation' AND id>=?1 AND id<?2 ORDER BY id",
            )?;
            let collected = ids
                .query_map(params![&prefix, &upper], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        for id in part_ids {
            let record = store::required(db, "participation", &id)?;
            current_edition(db, &record.reference)?;
            let part: Participation = serde_json::from_value(record.body)?;
            if part.work != work || id.strip_prefix(&prefix) != Some(part.persona.as_str()) {
                return Err(failure(
                    "Participant identity does not match this activity.",
                ));
            }
            let unavailable_persona = store::head(db, "persona", &part.persona)?
                .is_none_or(|p| p.body["lifecycle"].as_str() == Some("retired"));
            if unavailable_persona
                || resume_block(&part).is_some()
                || decision_in_flight(db, work, &part.persona)?
            {
                other_participants += 1;
            } else {
                members.push(Member {
                    persona: part.persona,
                    participation: record.reference,
                    continuation: part.continuation,
                });
            }
        }
        let refs: Vec<_> = members.iter().map(|m| &m.participation).collect();
        let fingerprint =
            crate::store::sha256_bytes(&serde_json::to_vec(&(&activity.reference, refs))?);
        Ok(Self {
            brief: activity.reference,
            members,
            other_participants,
            fingerprint,
        })
    }
}

fn current_edition(db: &Connection, r: &Reference) -> Result<()> {
    let mut stmt = db.prepare_cached(
        "SELECT revision,digest FROM versions WHERE kind=?1 AND id=?2 ORDER BY revision DESC LIMIT 1",
    )?;
    let latest: (i64, String) = stmt.query_row(
        (&r.kind, &r.id),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if r.revision < 1 || latest.0 != r.revision || latest.1 != r.digest {
        return Err(failure(format!(
            "Cannot verify the current edition of {}.",
            r.handle()
        )));
    }
    Ok(())
}

/// The caller holds the same IMMEDIATE transaction as a single resume.
/// Either every listed participant gets one request or none do.
pub(in crate::neural) fn request_all(
    db: &Connection,
    work: &str,
    operator: &str,
    reason: &str,
    expected: &str,
) -> Result<Value> {
    let plan = ResumePlan::at(db, work)?;
    if expected != plan.fingerprint {
        return Err(failure("The brief or the list of participants to resume changed. Review the list again. No requests were sent."));
    }
    if plan.members.is_empty() {
        return Err(failure(
            "No waiting or stopped participants are available to resume.",
        ));
    }
    let requests = plan
        .members
        .iter()
        .map(|m| {
            request_resume(
                db,
                work,
                &m.persona,
                operator,
                reason,
                &m.participation.handle(),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"work":work,"brief":plan.brief.handle(),"decision_requests":requests}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn stopped_part(work: &str, persona: &str) -> Participation {
        Participation {
            persona: persona.to_owned(),
            work: work.to_owned(),
            accepted: true,
            declined: false,
            departure: None,
            closed_by_activity: None,
            continuation: Continuation::Stop {
                reason: "done".to_owned(),
            },
            peer_request_cursors: BTreeMap::new(),
            peer_publication_bases: BTreeMap::new(),
            pending_resume: None,
            cursor: 0,
            turn: 1,
            context: Vec::new(),
            tools: Vec::new(),
            last_judgment: None,
            last_evaluation: None,
            appraisal_use: None,
        }
    }

    #[test]
    fn resume_plan_excludes_missing_persona_head_and_uncertain_invocation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            store::write(
                tx,
                "persona",
                "alice",
                0,
                &json!({"id": "alice", "label": "Alice", "lifecycle": "active"}),
                None,
            )?;
            store::write(
                tx,
                "persona",
                "bob",
                0,
                &json!({"id": "bob", "label": "Bob", "lifecycle": "active"}),
                None,
            )?;
            // Note: "ghost" intentionally has NO persona head!
            store::write(
                tx,
                "participation",
                "w1/alice",
                0,
                &stopped_part("w1", "alice"),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w1/bob",
                0,
                &stopped_part("w1", "bob"),
                None,
            )?;
            store::write(
                tx,
                "participation",
                "w1/ghost",
                0,
                &stopped_part("w1", "ghost"),
                None,
            )?;
            let snap = store::put(tx, &json!({"work": "w1"}))?;
            tx.execute(
                "INSERT INTO invocations(id,work,actor,state,snapshot,created,updated) VALUES('inv-bob-unc','w1','bob','uncertain',?1,1,1)",
                params![snap],
            )?;
            Ok(())
        })
        .expect("create store");

        let plan = ResumePlan::at(&store.db, "w1").expect("plan");
        assert_eq!(plan.members.len(), 1);
        assert_eq!(plan.members[0].persona, "alice");
        assert_eq!(plan.other_participants, 2);
    }
}
