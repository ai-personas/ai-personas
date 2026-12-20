//! Operator-only comparison. Replay one hypothetical input on each owner's
//! *adopted* packages. Nothing here supplies context or changes a persona.
use super::{character_paths, failure, store, subject, Result};
use crate::{
    neural::protocol::{Persona, PersonaOrigin},
    persona_model::{Appraisal, FeatureContract, FeatureValue},
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub type Values = BTreeMap<String, f64>;

#[derive(Serialize)]
pub struct Atlas {
    /// Only known axes appear here. A known zero is not an omitted input.
    pub inputs: Values,
    pub contract: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Recorded>,
    pub people: Vec<Entry>,
    pub scope: &'static str,
}

/// Only this decision received this input. Other projections are local, even
/// for a rollback to byte-identical weights or a different owner with equal values.
#[derive(Serialize, Deserialize)]
pub struct Recorded {
    pub decision: String,
    pub owner: String,
    pub work: String,
    pub epoch: u64,
    pub basis: String,
    pub provider_receipt: String,
    pub snapshot: String,
    pub package: String,
}

#[derive(Serialize)]
pub struct Entry {
    pub owner: String,
    #[serde(flatten)]
    pub reading: Reading,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Reading {
    Pending {
        profile: Profile,
    },
    Available {
        profile: Profile,
        epochs: Vec<Epoch>,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Serialize)]
pub struct Profile {
    pub label: String,
    pub identity: String,
    pub origin: String,
    pub persona_origin: PersonaOrigin,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compass_package: Option<String>,
    pub seed: String,
    pub seed_author: String,
}

#[derive(Serialize)]
pub struct Epoch {
    pub epoch: u64,
    pub kind: String,
    pub change: String,
    pub decision: String,
    pub reason: String,
    pub package: String,
    pub numerical: String,
    pub inclinations: Values,
}

pub fn parse_inputs(pairs: &[String]) -> Result<Values> {
    let mut values = Values::new();
    for pair in pairs {
        let (axis, value) = pair
            .split_once('=')
            .ok_or_else(|| failure("Use --input AXIS=VALUE; omitted axes stay unknown"))?;
        if values.insert(axis.into(), value.parse()?).is_some() {
            return Err(failure(format!("Duplicate atlas input: {axis}")));
        }
    }
    Ok(values)
}

/// Use one SQLite read snapshot for the whole ensemble. An unavailable
/// participant never turns into a zero vector or borrows a neighbour's model.
pub fn inspect(db: &Connection, owners: &[String], inputs: &Values) -> Result<Atlas> {
    let contract = FeatureContract::standard();
    let appraisal = Appraisal {
        features: inputs
            .iter()
            .map(|(axis, value)| {
                (
                    axis.clone(),
                    FeatureValue {
                        value: Some(*value),
                        interpretation: "Operator comparison input".into(),
                        evidence: vec![],
                    },
                )
            })
            .collect(),
        reconsideration: None,
    };
    appraisal.validate(&contract).map_err(failure)?;
    let all = {
        let mut q = db.prepare("SELECT id FROM heads WHERE kind='persona' ORDER BY id")?;
        let ids = q
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids
    };
    let selected = if owners.is_empty() { &all } else { owners };
    let mut seen = BTreeSet::new();
    let mut people = Vec::new();
    for owner in selected {
        if all.binary_search(owner).is_err() || !seen.insert(owner) {
            return Err(failure(format!(
                "Unknown or repeated atlas persona: {owner}"
            )));
        }
        let reading =
            history(db, owner, &contract, &appraisal).unwrap_or_else(|e| Reading::Unavailable {
                reason: e.to_string(),
            });
        people.push(Entry {
            owner: owner.clone(),
            reading,
        });
    }
    Ok(Atlas { inputs: inputs.clone(), contract: contract.digest().map_err(failure)?, source: None, people,
        scope: "Local forward arithmetic on one shared input, not an observed decision, quality score or evidence of beneficial maturation." })
}

/// A received appraisal can be used as the common numerical situation. Neither
/// the original prompt nor its support, interpretation or authority is copied
/// into another persona. Read and verify the source in the same transaction.
pub fn from_decision(db: &Connection, owners: &[String], decision: &str) -> Result<Atlas> {
    let mut trace = character_paths::inspect(
        db,
        None,
        &character_paths::Query {
            decision: decision.into(),
            axis: None,
            hidden_unit: None,
            compare: None,
        },
    )?;
    let appraisal: Appraisal = serde_json::from_value(trace["appraisal"].take())?;
    let values = appraisal
        .features
        .into_iter()
        .filter_map(|(id, feature)| feature.value.map(|v| (id, v)))
        .collect();
    let supplied: Values = serde_json::from_value(trace["supplied"]["paths"]["outputs"].take())?;
    trace["package"] = trace["supplied"]["package"].take();
    let source: Recorded = serde_json::from_value(trace)?;
    let call = source
        .decision
        .strip_prefix("experience:")
        .and_then(|r| r.strip_suffix("@1"))
        .ok_or_else(|| failure("Choose an exact accepted decision"))?;
    super::accepted(db, &source.owner, call, false)?;
    let mut selected = owners.to_vec();
    let source_only = !selected.is_empty() && !selected.contains(&source.owner);
    if source_only {
        selected.push(source.owner.clone());
    }
    let mut atlas = inspect(db, &selected, &values)?;
    let author = atlas.people.iter().find(|e| e.owner == source.owner);
    if !matches!(author.map(|p| &p.reading), Some(Reading::Available { epochs, .. }) if epochs.iter().any(|e|
        e.epoch == source.epoch && e.package == source.package && e.inclinations == supplied))
    {
        return Err(failure(
            "The source decision does not match its owner's adopted epoch and outputs",
        ));
    }
    if source_only {
        atlas.people.retain(|e| e.owner != source.owner);
    }
    atlas.scope = "Only the source decision received the recorded input. Every other epoch or owner is a local comparison, not an observed action or a quality verdict.";
    atlas.source = Some(source);
    Ok(atlas)
}

fn history(
    db: &Connection,
    owner: &str,
    contract: &FeatureContract,
    appraisal: &Appraisal,
) -> Result<Reading> {
    let head = store::required(db, "persona", owner)?;
    let identity = head.reference.handle();
    let origin = store::exact(db, &format!("persona:{owner}@1"))?;
    let now: Persona = serde_json::from_value(head.body)?;
    let seed: Persona = serde_json::from_value(origin.body)?;
    let persona_origin = if matches!(now.origin, PersonaOrigin::FreshSeed) {
        seed.origin.clone()
    } else {
        now.origin.clone()
    };
    let origin_conflict = !matches!(seed.origin, PersonaOrigin::FreshSeed)
        && !matches!(now.origin, PersonaOrigin::FreshSeed)
        && seed.origin != now.origin;
    let imported_compass = match &seed.origin {
        PersonaOrigin::ImportedCompass {
            package_digest,
            source,
        } => Some((package_digest.as_str(), source.as_str())),
        _ => None,
    };
    let valid_seed_state = match imported_compass {
        Some((pkg_digest, _)) => {
            !pkg_digest.is_empty()
                && seed.epoch == 1
                && seed.model.as_deref() == Some(pkg_digest)
        }
        None => seed.epoch == 0 && seed.model.is_none(),
    };
    if store::exact(db, &identity)?.reference != head.reference
        || now.id != owner
        || seed.id != owner
        || origin_conflict
        || !valid_seed_state
        || seed.seed != now.seed
        || seed.seed_author != now.seed_author
    {
        return Err(failure(
            "Identity or starting profile differs from its retained record",
        ));
    }
    let compass_package = imported_compass.map(|(pkg_digest, _)| format!("object:{pkg_digest}"));
    let profile = Profile {
        label: now.label,
        identity,
        origin: origin.reference.handle(),
        persona_origin,
        compass_package,
        seed: seed.seed,
        seed_author: seed.seed_author,
    };
    let mut statement = db.prepare(
        "SELECT seq, digest, invocation FROM events WHERE actor=?1 AND kind='model_changed' ORDER BY seq",
    )?;
    let changes: Vec<(i64, String, Option<String>)> = statement
        .query_map([owner], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut epochs = Vec::new();
    let mut previous = None;
    if let Some((pkg_digest, import_source)) = imported_compass {
        let package = character_paths::package(db, pkg_digest, owner)?;
        let reason = if import_source.trim().is_empty() {
            "Imported pre-existing compass weights at Epoch 1.".to_owned()
        } else {
            format!("Imported pre-existing compass weights from {import_source} at Epoch 1.")
        };
        epochs.push(Epoch {
            epoch: 1,
            kind: "imported_compass".to_owned(),
            change: origin.reference.handle(),
            decision: origin.reference.handle(),
            reason,
            package: format!("object:{pkg_digest}"),
            numerical: package.numerical_digest(contract).map_err(failure)?,
            inclinations: package
                .evaluate(contract, appraisal)
                .map_err(failure)?
                .inclinations(),
        });
        previous = Some(pkg_digest.to_owned());
    }
    for (seq, event_digest, invocation) in changes {
        let reference = format!("experience:event-{seq}@1");
        if let Some((pkg_digest, _)) = imported_compass {
            if epochs.len() == 1 {
                let event: Value = store::object(db, &event_digest)?;
                if event["epoch"].as_u64() == Some(1) && event["model"].as_str() == Some(pkg_digest)
                {
                    if let Some(reason) = event["choice"]["reason"]
                        .as_str()
                        .filter(|r| !r.trim().is_empty())
                    {
                        epochs[0].reason = reason.to_owned();
                    }
                    epochs[0].change = reference;
                    if let Some(call) = invocation.as_deref().filter(|s| !s.is_empty()) {
                        epochs[0].decision = format!("experience:{call}@1");
                    }
                    continue;
                }
            }
        }
        // The same verifier as the single-generation inspector: accepted
        // decision, authoring candidate, exact persona versions and switch.
        let switch = subject::resolve(db, Some(owner), &reference)?;
        let epoch = epochs.len() as u64 + 1;
        if switch.epoch != Some(epoch) || switch.alternate != previous {
            return Err(failure(
                "Model switches do not form one continuous adoption history",
            ));
        }
        let package = character_paths::package(db, &switch.supplied, owner)?;
        let field = |key: &str| {
            switch.detail[key]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| failure(format!("Model switch lacks {key}")))
        };
        epochs.push(Epoch {
            epoch,
            kind: field("kind")?,
            change: reference,
            decision: field("decision")?,
            reason: field("reason")?,
            package: format!("object:{}", switch.supplied),
            numerical: package.numerical_digest(contract).map_err(failure)?,
            inclinations: package
                .evaluate(contract, appraisal)
                .map_err(failure)?
                .inclinations(),
        });
        previous = Some(switch.supplied);
    }
    if now.model != previous || now.epoch != epochs.len() as u64 {
        return Err(failure(
            "Active identity differs from its recorded model switches",
        ));
    }
    Ok(if epochs.is_empty() {
        Reading::Pending { profile }
    } else {
        Reading::Available { profile, epochs }
    })
}
