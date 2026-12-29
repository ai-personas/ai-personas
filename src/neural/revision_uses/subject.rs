use super::*;
use crate::neural::{
    adoption::{AdoptionRecord, AdoptionTransition},
    protocol::{InitializeModel, NextModel, PatchModel, Persona, PersonaOrigin},
    provider_evidence::Accepted,
};

pub(super) struct Subject {
    pub owner: String,
    pub supplied: String,
    pub supplied_numerical: String,
    pub alternate: Option<String>,
    pub alternate_numerical: Option<String>,
    pub epoch: Option<u64>,
    pub detail: Value,
}

struct Proposal {
    record: store::Record,
    author: Accepted,
    wrapper_digest: String,
    numerical_digest: String,
    prior_numerical_digest: Option<String>,
}

fn candidate(db: &Connection, who: Option<&str>, handle: &str) -> Result<Proposal> {
    let record = store::exact(db, handle)?;
    let body = &record.body;
    let owner = body["owner"]
        .as_str()
        .ok_or_else(|| failure("Candidate has no owner"))?;
    if record.reference.kind != "candidate"
        || record.reference.revision != 1
        || record.reference.handle() != handle
        || who.is_some_and(|p| p != owner)
    {
        return Err(failure("Choose an exact candidate owned by the observer"));
    }
    let digest = body["model"]
        .as_str()
        .ok_or_else(|| failure("Candidate has no package"))?;
    let proposed = character_paths::package(db, digest, owner)?;
    let call: String = db.query_row(
        "SELECT invocation FROM versions WHERE kind='candidate' AND id=?1 AND revision=?2",
        params![record.reference.id, record.reference.revision],
        |row| row.get(0),
    )?;
    let author = accepted(db, owner, &call, true)?;
    if !store::written_by(db, &record, &call)? || body["predecessor"] != json!(proposed.predecessor)
        || proposed.predecessor != author.snapshot.model
        || body["intent"] != proposed.intent
        || body["evidence"] != json!(proposed.evidence)
    {
        return Err(failure(
            "Candidate differs from its package or its author's active predecessor",
        ));
    }
    let contract = crate::persona_model::FeatureContract::standard();
    let prior = proposed
        .predecessor
        .as_deref()
        .map(|id| character_paths::package(db, id, owner))
        .transpose()?;
    let wrapper_digest = proposed.digest().map_err(failure)?;
    let numerical_digest = proposed.numerical_digest(&contract).map_err(failure)?;
    let prior_numerical_digest = prior
        .as_ref()
        .map(|p| p.numerical_digest(&contract).map_err(failure))
        .transpose()?;
    let mut authored = false;
    for op in author.response["operations"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let (package, question) = match (op["tool"].as_str(), prior.as_ref()) {
            (Some("persona.initialize"), None) => {
                let input: InitializeModel = serde_json::from_value(op["input"].clone())?;
                (input.resolve_package(&contract).map_err(failure)?, None)
            }
            (Some("persona.patch"), Some(parent)) => {
                let mut raw_op: crate::neural::protocol::Operation =
                    serde_json::from_value(op.clone())?;
                let input: PatchModel = if crate::neural::operations::resolve_operation(
                    &mut raw_op,
                    &std::collections::BTreeMap::new(),
                )
                .is_ok()
                {
                    serde_json::from_value(raw_op.input)?
                } else {
                    let choice =
                        crate::neural::accepted_choice::Choice::recorded(db, owner, &call)?;
                    let (resolved_op, _, _) =
                        choice.operation(db, "persona.patch", "candidate", &json!(handle))?;
                    if resolved_op.id == raw_op.id {
                        serde_json::from_value(resolved_op.input)?
                    } else {
                        continue;
                    }
                };
                (
                    parent.patch(&contract, &input.patch).map_err(failure)?,
                    input.development,
                )
            }
            _ => continue,
        };
        if package.digest().map_err(failure)? == digest
            && body["development"] == json!(question)
        {
            if let Some(issued_digests) = super::issued::receipt(
                db,
                &author,
                &record,
                &proposed,
                &contract,
                (
                    op["tool"].as_str().unwrap_or_default(),
                    op["id"].as_str().unwrap_or_default(),
                ),
            )? {
                if issued_digests.wrapper_digest == wrapper_digest
                    && issued_digests.numerical_digest == numerical_digest
                {
                    authored = true;
                    break;
                }
            }
        }
    }
    if !authored {
        return Err(failure(
            "Candidate package was not authored by its recorded decision",
        ));
    }
    let fields = ["numerical", "prior_numerical", "numerical_change"];
    if fields.iter().any(|key| body.get(key).is_none())
        || body["numerical"] != numerical_digest
        || body["prior_numerical"] != json!(prior_numerical_digest)
        || body["numerical_change"]
            != json!(prior_numerical_digest
                .as_ref()
                .map(|p| p != &numerical_digest))
    {
        return Err(failure(
            "Candidate numerical fingerprints differ from its character packages",
        ));
    }
    Ok(Proposal {
        record,
        author,
        wrapper_digest,
        numerical_digest,
        prior_numerical_digest,
    })
}

/// A supported model switch or comparison takes an edition issued by an
/// accepted decision, not an object from the filesystem or an operator payload.
pub(in crate::neural) fn issued_candidate(db: &Connection, owner: &str, handle: &str) -> Result<store::Record> {
    Ok(candidate(db, Some(owner), handle)?.record)
}

/// A rollback's package predecessor is not necessarily the active character
/// preceding the rollback. Look up the switch into the *recorded* epoch.
pub(in crate::neural) fn preceding_epoch(
    db: &Connection, owner: &str, config: &str, epoch: u64, package: &str,
) -> Result<(String, String)> {
    if epoch < 2 {
        return Err(failure("The first active epoch has no preceding active character"));
    }
    let identity = store::exact(db, config)?;
    let r = &identity.reference;
    if r.kind != "persona" || r.id != owner || identity.body["epoch"] != epoch
        || identity.body["model"] != package
    {
        return Err(failure("The recorded decision and its identity edition differ"));
    }
    let mut q = db.prepare_cached(
        "SELECT e.seq FROM versions v JOIN events e ON e.invocation=v.invocation
        JOIN objects o ON o.digest=e.digest WHERE v.kind='persona' AND v.id=?1 AND v.revision<=?2
        AND e.kind='model_changed' AND e.actor=?1 AND e.target=?1
        AND json_valid(CAST(o.bytes AS TEXT))
        AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.epoch') END=?3 LIMIT 2",
    )?;
    let bound = i64::try_from(epoch).map_err(|_| failure("Recorded epoch is out of range"))?;
    let seqs = q.query_map(params![owner, r.revision, bound], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let [seq] = seqs.as_slice() else {
        return Err(failure("A unique switch into the recorded epoch could not be established"));
    };
    let change = format!("experience:event-{seq}@1");
    let switch = resolve(db, Some(owner), &change)?;
    if switch.epoch != Some(epoch) || switch.supplied != package {
        return Err(failure("The switch did not supply this decision's character"));
    }
    let previous = switch.alternate.ok_or_else(|| failure("The switch has no prior active package"))?;
    Ok((previous, change))
}

fn resolve_imported_compass(
    db: &Connection,
    who: Option<&str>,
    reference: &str,
    meta: &Value,
) -> Result<Subject> {
    if meta["reference"].as_str() != Some(reference)
        || !reference.starts_with("experience:event-")
        || !reference.ends_with("@1")
    {
        return Err(failure(
            "Choose an exact imported compass activation event handle",
        ));
    }
    let owner = meta["target"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| failure("Imported compass event is missing its persona owner"))?;
    if who.is_some_and(|p| p != owner) {
        return Err(failure(
            "Choose an imported compass event owned by the observer",
        ));
    }
    let event_digest = meta["source"]
        .as_str()
        .and_then(|s| s.strip_prefix("object:"))
        .ok_or_else(|| failure("Imported compass event is missing its retained object"))?;
    let event: Value = store::object(db, event_digest)?;
    if event["origin"].as_str() != Some("imported_compass")
        || event["persona"].as_str() != Some(owner)
        || event["epoch"].as_u64() != Some(1)
    {
        return Err(failure("Choose a model change or its authoring decision"));
    }
    let wrapper_digest = event["wrapper_digest"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| failure("Imported compass event is missing its wrapper digest"))?;
    let origin = store::exact(db, &format!("persona:{owner}@1"))?;
    let persona: Persona = serde_json::from_value(origin.body)?;
    let PersonaOrigin::ImportedCompass {
        package_digest,
        source,
    } = &persona.origin
    else {
        return Err(failure(
            "Imported compass event does not match an ImportedCompass persona",
        ));
    };
    if persona.id != owner
        || persona.epoch != 1
        || persona.model.as_deref() != Some(wrapper_digest)
        || package_digest != wrapper_digest
        || event["persona_reference"]
            .as_str()
            .is_some_and(|r| r != origin.reference.handle())
    {
        return Err(failure(
            "Imported compass event differs from its retained Epoch 1 persona record",
        ));
    }
    let contract = crate::persona_model::FeatureContract::standard();
    let package = character_paths::package(db, wrapper_digest, owner)?;
    let computed_wrapper = package.digest().map_err(failure)?;
    let computed_numerical = package.numerical_digest(&contract).map_err(failure)?;
    if computed_wrapper != wrapper_digest {
        return Err(failure(
            "Imported compass package wrapper digest differs from its retained event",
        ));
    }
    if event["numerical_digest"].as_str() != Some(computed_numerical.as_str()) {
        return Err(failure(
            "Imported compass package numerical digest differs from its retained event",
        ));
    }
    let reason = if source.trim().is_empty() {
        "Imported compass package at Epoch 1".to_owned()
    } else {
        format!("Imported compass package from {source}")
    };
    Ok(Subject {
        owner: owner.to_owned(),
        supplied: computed_wrapper.clone(),
        supplied_numerical: computed_numerical.clone(),
        alternate: None,
        alternate_numerical: None,
        epoch: Some(1),
        detail: json!({
            "kind": "initial_activation",
            "reference": reference,
            "decision": reference,
            "before": Value::Null,
            "after": computed_wrapper,
            "wrapper_digest": computed_wrapper,
            "numerical_digest": computed_numerical,
            "prior_wrapper_digest": Value::Null,
            "prior_numerical_digest": Value::Null,
            "numerical_change": Value::Null,
            "epoch": 1_u64,
            "identity": origin.reference.handle(),
            "work": meta["work"],
            "reason": reason,
            "follow_up": Value::Null,
            "candidate": Value::Null,
            "origin": "imported_compass",
            "source": source,
            "imported_compass": true,
            "response_binding": "imported_compass",
        }),
    })
}

pub(super) fn resolve(db: &Connection, who: Option<&str>, reference: &str) -> Result<Subject> {
    if reference.starts_with("adoption:") {
        let rec = store::exact(db, reference)?;
        if rec.reference.kind != "adoption" || rec.reference.handle() != reference {
            return Err(failure("Choose an exact adoption:<id>@<rev> handle"));
        }
        let adoption: AdoptionRecord = serde_json::from_value(rec.body)?;
        if who.is_some_and(|p| p != adoption.owner) {
            return Err(failure("Choose an adoption record owned by the observer"));
        }
        if !adoption.model_changed_event.starts_with("experience:") {
            return Err(failure(
                "Adoption record is missing a valid model_changed event handle",
            ));
        }
        let mut resolved = resolve(db, Some(&adoption.owner), &adoption.model_changed_event)?;
        let is_imported_compass = resolved.detail["imported_compass"].as_bool() == Some(true);
        if is_imported_compass
            && (adoption.epoch != 1
                || adoption.transition != AdoptionTransition::InitialActivation
                || adoption.prior_wrapper_digest.is_some()
                || adoption.prior_numerical_digest.is_some()
                || Some(adoption.identity.as_str()) != resolved.detail["identity"].as_str())
        {
            return Err(failure(
                "Imported compass adoption must be an Epoch 1 initial activation matching its origin persona",
            ));
        }
        fn strip_exp(s: &str) -> &str {
            s.strip_prefix("experience:")
                .and_then(|rest| rest.strip_suffix("@1"))
                .unwrap_or(s)
        }
        let expected_decision = resolved.detail["decision"].as_str().unwrap_or("");
        let expected_transition = match resolved.detail["kind"].as_str() {
            Some("initial_activation") => Some(AdoptionTransition::InitialActivation),
            Some("activation") => Some(AdoptionTransition::Activation),
            Some("rollback") => Some(AdoptionTransition::Rollback),
            _ => None,
        };
        if resolved.owner != adoption.owner
            || resolved.epoch != Some(adoption.epoch)
            || expected_transition != Some(adoption.transition)
            || resolved.supplied != adoption.wrapper_digest
            || resolved.supplied_numerical != adoption.numerical_digest
            || resolved.alternate != adoption.prior_wrapper_digest
            || adoption
                .prior_numerical_digest
                .as_ref()
                .is_some_and(|p| resolved.alternate_numerical.as_ref() != Some(p))
            || strip_exp(&adoption.decision) != strip_exp(expected_decision)
        {
            return Err(failure(
                "Adoption record differs from its verified model_changed switch",
            ));
        }
        resolved.detail["adoption"] = json!(rec.reference.handle());
        resolved.detail["adoption_status"] = json!(adoption.status);
        resolved.detail["adoption_transition"] = json!(adoption.transition);
        return Ok(resolved);
    }
    if reference.starts_with("candidate:") {
        let proposal = candidate(db, who, reference)?;
        let body = &proposal.record.body;
        let predecessor = body["predecessor"].as_str().ok_or_else(|| {
            failure("An initial candidate has no preceding character. Select its recorded activation to inspect later use.")
        })?;
        let prior_numerical = proposal
            .prior_numerical_digest
            .ok_or_else(|| failure("Candidate is missing prior numerical digest"))?;
        let proposed = proposal.wrapper_digest;
        let proposed_numerical = proposal.numerical_digest;
        let author = proposal.author;
        return Ok(Subject {
            owner: author.snapshot.actor,
            supplied: predecessor.into(),
            supplied_numerical: prior_numerical.clone(),
            alternate: Some(proposed.clone()),
            alternate_numerical: Some(proposed_numerical.clone()),
            epoch: None,
            detail: json!({
                "kind": "candidate",
                "reference": reference,
                "before": predecessor,
                "after": proposed,
                "wrapper_digest": proposed,
                "numerical_digest": proposed_numerical,
                "prior_wrapper_digest": predecessor,
                "prior_numerical_digest": prior_numerical,
                "numerical_change": prior_numerical != proposed_numerical,
                "proposal_decision": format!("experience:{}@1", author.snapshot.invocation),
                "development": body["development"],
                "response_binding": author.binding,
            }),
        });
    }
    let meta = experience::metadata(db, who, reference)?;
    if meta["kind"].as_str() == Some("import") && meta["invocation"].is_null() {
        return resolve_imported_compass(db, who, reference, &meta);
    }
    let call = meta["invocation"]
        .as_str()
        .ok_or_else(|| failure("Choose a model change or its authoring decision"))?;
    let owner = meta["actor"]
        .as_str()
        .ok_or_else(|| failure("Model change has no owner"))?;
    let mut switches = db.prepare_cached(
        "SELECT seq,digest,actor,target,work FROM events WHERE invocation=?1 AND kind='model_changed' LIMIT 2",
    )?;
    let mut rows = switches.query([call])?;
    let row = rows.next()?.ok_or_else(|| failure("This decision has no retained model switch"))?;
    let sequence: i64 = row.get(0)?;
    let digest: String = row.get(1)?;
    if row.get_ref(2)?.as_str()? != owner
        || row.get_ref(3)?.as_str()? != owner
        || meta["work"] != row.get_ref(4)?.as_str()?
        || rows.next()?.is_some()
    {
        return Err(failure("The model switch is ambiguous or attributed to a different participant or activity"));
    }
    let event_ref = format!("experience:event-{sequence}@1");
    if reference != event_ref
        && !(reference == format!("experience:{call}@1") && meta["kind"] == "accepted_decision")
    {
        return Err(failure(
            "Choose the exact model change event or activation decision",
        ));
    }
    let event: Value = store::object(db, &digest)?;
    let original = accepted(db, owner, call, true)?;
    let observed = original.snapshot.observation_through;
    if meta["work"] != original.snapshot.work || sequence <= observed {
        return Err(failure("The model switch must follow its authorizing input in the same activity"));
    }
    // Only decisions with an already active model write ordinary decision_effects.
    let original = if original.snapshot.model.is_some() {
        let choice = crate::neural::accepted_choice::Choice::from_accepted(db, original)?;
        if !choice.contains(sequence) {
            return Err(failure("The model switch falls outside its accepting decision"));
        }
        choice.accepted
    } else {
        original
    };
    let snap = &original.snapshot;
    let old = store::exact(db, &format!("persona:{owner}@{}", snap.persona_revision))?;
    let next = store::exact(
        db,
        &format!(
            "persona:{owner}@{}",
            snap.persona_revision
                .checked_add(1)
                .ok_or_else(|| failure("Persona revision overflow"))?
        ),
    )?;
    let writer: String = db.query_row(
        "SELECT invocation FROM versions WHERE kind='persona' AND id=?1 AND revision=?2",
        params![owner, next.reference.revision],
        |row| row.get(0),
    )?;
    let epoch = snap
        .epoch
        .checked_add(1)
        .ok_or_else(|| failure("Character epoch overflow"))?;
    let model = event["model"]
        .as_str()
        .ok_or_else(|| failure("Missing activated character"))?;
    let decision: NextModel = serde_json::from_value(original.response["next_model"].clone())?;
    let recorded: NextModel = serde_json::from_value(event["choice"].clone())?;
    let fingerprint_keys = [
        "previous_package",
        "numerical",
        "prior_numerical",
        "numerical_change",
    ];
    if writer != call
        || old.body["id"] != owner
        || next.body["id"] != owner
        || next.body["model"] != model
        || next.body["epoch"] != epoch
        || old.body["model"] != json!(snap.model)
        || old.body["epoch"] != snap.epoch
        || fingerprint_keys.iter().any(|k| event.get(k).is_none())
        || event["previous_package"] != json!(snap.model)
        || event["epoch"] != epoch
        || serde_json::to_value(&decision)? != serde_json::to_value(&recorded)?
    {
        return Err(failure(
            "Model change differs from its accepted decision or identity revisions",
        ));
    }
    let kind = match &decision {
        NextModel::Activate {
            candidate: ref_id,
            expected_model,
            ..
        } => {
            let proposal = candidate(db, Some(owner), ref_id)?.record;
            let expected_digest = expected_model
                .as_deref()
                .map(|s| s.strip_prefix("object:").unwrap_or(s));
            if expected_digest != snap.model.as_deref()
                || proposal.body["model"] != model
                || proposal.body["predecessor"] != json!(snap.model)
            {
                return Err(failure(
                    "Activation differs from its candidate or predecessor",
                ));
            }
            if snap.model.is_none() {
                "initial_activation"
            } else {
                "activation"
            }
        }
        NextModel::Rollback {
            model: target,
            expected_model,
            ..
        } => {
            let target_digest = target.strip_prefix("object:").unwrap_or(target.as_str());
            let expected_digest = expected_model
                .strip_prefix("object:")
                .unwrap_or(expected_model.as_str());
            if target_digest != model || snap.model.as_deref() != Some(expected_digest) {
                return Err(failure(
                    "The accepted rollback choice differs from the active or target character package",
                ));
            }
            let mut ancestor = character_paths::package(db, expected_digest, owner)?.predecessor;
            while let Some(id) = ancestor.as_deref() {
                if id == target_digest {
                    break;
                }
                ancestor = character_paths::package(db, id, owner)?.predecessor;
            }
            if ancestor.is_none() {
                return Err(failure("Rollback did not return to an ancestor"));
            }
            "rollback"
        }
        _ => {
            return Err(failure(
                "The accepted model choice does not establish this transition",
            ))
        }
    };
    let contract = crate::persona_model::FeatureContract::standard();
    let after = character_paths::package(db, model, owner)?;
    let before = snap
        .model
        .as_deref()
        .map(|p| character_paths::package(db, p, owner))
        .transpose()?;
    let previous = before
        .map(|p| p.numerical_digest(&contract).map_err(failure))
        .transpose()?;
    let numerical = after.numerical_digest(&contract).map_err(failure)?;
    if event["numerical"] != numerical
        || event["prior_numerical"] != json!(previous)
        || event["numerical_change"] != json!(previous.as_ref().map(|p| p != &numerical))
    {
        return Err(failure(
            "Model change numerical fingerprints differ from the retained packages",
        ));
    }
    let numerical_change = previous.as_ref().map(|p| p != &numerical);
    Ok(Subject {
        owner: owner.into(),
        supplied: model.into(),
        supplied_numerical: numerical.clone(),
        alternate: snap.model.clone(),
        alternate_numerical: previous.clone(),
        epoch: Some(epoch),
        detail: json!({
            "kind": kind,
            "reference": event_ref,
            "decision": format!("experience:{call}@1"),
            "before": snap.model,
            "after": model,
            "wrapper_digest": model,
            "numerical_digest": numerical,
            "prior_wrapper_digest": snap.model,
            "prior_numerical_digest": previous,
            "numerical_change": numerical_change,
            "epoch": epoch,
            "identity": next.reference.handle(),
            "work": snap.work,
            "reason": event["choice"]["reason"],
            "follow_up": event["choice"]["follow_up"],
            "candidate": event["choice"]["candidate"],
            "response_binding": original.binding,
        }),
    })
}
