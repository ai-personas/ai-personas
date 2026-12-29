//! First-class immutable adoption records tracking every character model switch,
//! rollback supersession, and post-adoption follow-up status per `(owner, epoch)`.
use super::{failure, store, Result};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionStatus {
    ActiveUnderObservation,
    Supported,
    Regressed,
    RolledBack,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdoptionTransition {
    InitialActivation,
    Activation,
    Rollback,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AdoptionRecord {
    pub owner: String,
    pub epoch: u64,
    pub transition: AdoptionTransition,
    pub status: AdoptionStatus,
    pub decision: String,
    pub model_changed_event: String,
    pub work: String,
    pub identity: String,
    pub wrapper_digest: String,
    pub numerical_digest: String,
    #[serde(default)]
    pub prior_wrapper_digest: Option<String>,
    #[serde(default)]
    pub prior_numerical_digest: Option<String>,
    #[serde(default)]
    pub numerical_change: Option<bool>,
    #[serde(default)]
    pub candidate: Option<String>,
    #[serde(default)]
    pub development: Option<String>,
    #[serde(default)]
    pub assessment: Option<String>,
    pub reason: String,
    #[serde(default)]
    pub inspected_evidence: Vec<String>,
    #[serde(default)]
    pub follow_up_plan: Option<String>,
    #[serde(default)]
    pub restored_from_epoch: Option<u64>,
    #[serde(default)]
    #[schemars(with = "Vec<serde_json_raw::Value>")]
    pub invalidated_contextual_evaluations: Vec<Value>,
    #[serde(default)]
    pub status_updated_by: Option<String>,
    #[serde(default)]
    pub status_reason: Option<String>,
    #[serde(default)]
    pub status_evidence: Vec<String>,
    #[serde(default)]
    pub superseded_by_adoption: Option<String>,
    pub created_unix: i64,
}

pub fn id_for(owner: &str, epoch: u64) -> String {
    format!("{owner}-e{epoch}")
}

pub fn head_for_epoch(
    db: &Connection,
    owner: &str,
    epoch: u64,
) -> Result<Option<store::Record>> {
    store::head(db, "adoption", &id_for(owner, epoch))
}

pub fn record_switch(
    db: &Connection,
    invocation: &str,
    record: &AdoptionRecord,
) -> Result<store::Reference> {
    if record.owner.trim().is_empty() || record.epoch == 0 {
        return Err(failure(
            "Adoption record requires a nonblank owner and a positive epoch",
        ));
    }
    let id = id_for(&record.owner, record.epoch);
    if store::head(db, "adoption", &id)?.is_some() {
        return Err(failure(format!(
            "Adoption record adoption:{id} already exists and cannot be overwritten"
        )));
    }
    let inv = (!invocation.trim().is_empty()).then_some(invocation);
    store::write(db, "adoption", &id, 0, record, inv)
}

pub fn mark_rolled_back(
    db: &Connection,
    owner: &str,
    superseded_epoch: u64,
    invocation: &str,
    superseded_by: &str,
    reason: &str,
    evidence: &[String],
) -> Result<Option<store::Reference>> {
    let Some(existing) = head_for_epoch(db, owner, superseded_epoch)? else {
        return Ok(None);
    };
    let mut record: AdoptionRecord = serde_json::from_value(existing.body)?;
    if record.owner != owner || record.epoch != superseded_epoch {
        return Err(failure(
            "Adoption record identity differs from the superseded owner or epoch",
        ));
    }
    record.status = AdoptionStatus::RolledBack;
    record.status_updated_by = Some(invocation.to_owned());
    record.status_reason = Some(reason.to_owned());
    record.status_evidence = evidence.to_vec();
    record.superseded_by_adoption = Some(superseded_by.to_owned());
    let reference = store::write(
        db,
        "adoption",
        &existing.reference.id,
        existing.reference.revision,
        &record,
        Some(invocation),
    )?;
    Ok(Some(reference))
}

pub fn update_follow_up_status(
    db: &Connection,
    owner: &str,
    epoch: u64,
    invocation: &str,
    status: AdoptionStatus,
    reason: &str,
    evidence: Vec<String>,
) -> Result<Option<store::Reference>> {
    let Some(existing) = head_for_epoch(db, owner, epoch)? else {
        return Ok(None);
    };
    let mut record: AdoptionRecord = serde_json::from_value(existing.body)?;
    if record.owner != owner || record.epoch != epoch {
        return Err(failure(
            "Adoption record identity differs from the updated owner or epoch",
        ));
    }
    if record.status == AdoptionStatus::RolledBack && status != AdoptionStatus::RolledBack {
        return Ok(None);
    }
    record.status = status;
    record.status_updated_by = Some(invocation.to_owned());
    record.status_reason = Some(reason.to_owned());
    record.status_evidence = evidence;
    let reference = store::write(
        db,
        "adoption",
        &existing.reference.id,
        existing.reference.revision,
        &record,
        Some(invocation),
    )?;
    Ok(Some(reference))
}

pub fn candidate_already_adopted(
    db: &Connection,
    owner: &str,
    candidate: &str,
) -> Result<Option<AdoptionRecord>> {
    let mut matched: Option<AdoptionRecord> = None;
    for record in store::list(db, "adoption")? {
        if record.body["owner"].as_str() != Some(owner) {
            continue;
        }
        if record.body["candidate"].as_str() != Some(candidate) {
            continue;
        }
        let parsed: AdoptionRecord = serde_json::from_value(record.body)?;
        if matched
            .as_ref()
            .is_none_or(|prev| parsed.epoch >= prev.epoch)
        {
            matched = Some(parsed);
        }
    }
    Ok(matched)
}

pub fn list_for(db: &Connection, owner: Option<&str>) -> Result<Vec<Value>> {
    let mut records: Vec<store::Record> = store::list(db, "adoption")?
        .into_iter()
        .filter(|record| owner.is_none_or(|who| record.body["owner"].as_str() == Some(who)))
        .collect();
    records.sort_by(|a, b| {
        let a_owner = a.body["owner"].as_str().unwrap_or("");
        let b_owner = b.body["owner"].as_str().unwrap_or("");
        let a_epoch = a.body["epoch"].as_u64().unwrap_or(0);
        let b_epoch = b.body["epoch"].as_u64().unwrap_or(0);
        a_owner
            .cmp(b_owner)
            .then_with(|| a_epoch.cmp(&b_epoch))
            .then_with(|| a.reference.id.cmp(&b.reference.id))
    });
    let mut items = Vec::with_capacity(records.len());
    for record in records {
        let mut body = record.body;
        body["reference"] = json!(record.reference.handle());
        items.push(body);
    }
    Ok(items)
}
