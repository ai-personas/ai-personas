//! Single-pass read-only SQLite loading and in-memory evaluation for Character Atlas.
use super::{
    controls::{preset_values, SCENARIO_PRESETS},
    evolution::atlas_evolution_signal,
    model, portrait, Atlas, Values,
};
use ai_personas::{
    neural::protocol::{Persona, PersonaOrigin},
    persona_model::{Appraisal, FeatureContract, FeatureValue, ModelPackage},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
    sync::Arc,
    time::Duration,
};

pub(super) use super::super::radar::standard_contract;

struct LoadedProfile {
    label: String,
    identity: String,
    origin: String,
    seed: String,
    seed_author: String,
    persona_origin: PersonaOrigin,
}

impl LoadedProfile {
    fn to_profile(&self) -> model::Profile {
        let compass_package = match &self.persona_origin {
            PersonaOrigin::ImportedCompass { package_digest, .. } => {
                Some(format!("object:{package_digest}"))
            }
            _ => None,
        };
        model::Profile {
            label: self.label.clone(),
            identity: self.identity.clone(),
            origin: self.origin.clone(),
            persona_origin: self.persona_origin.clone(),
            compass_package,
            seed: self.seed.clone(),
            seed_author: self.seed_author.clone(),
        }
    }
}

struct LoadedEpoch {
    epoch: u64,
    kind: String,
    change: String,
    decision: String,
    reason: String,
    package: String,
    numerical: String,
    model: Arc<ModelPackage>,
}

enum LoadedPersonaReading {
    Pending {
        profile: LoadedProfile,
    },
    Available {
        profile: LoadedProfile,
        epochs: Vec<LoadedEpoch>,
    },
    Unavailable {
        reason: String,
    },
}

struct LoadedPersona {
    owner: String,
    reading: LoadedPersonaReading,
}

pub(super) struct LoadedAtlasModels {
    pub(super) identities: Vec<String>,
    contract_digest: String,
    people: Vec<LoadedPersona>,
    pub(super) arch_by_package: BTreeMap<String, portrait::ArchSummary>,
}

pub(super) fn open_atlas_db(root: &Path) -> Result<Connection, String> {
    let db = Connection::open_with_flags(
        root.join("neural.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| e.to_string())?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    db.execute_batch(
        "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384; BEGIN DEFERRED;",
    )
    .map_err(|e| e.to_string())?;
    let format: String = db
        .query_row(
            "SELECT value FROM metadata WHERE key='format'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if format != "neural-runtime-v2" {
        return Err("Unsupported workspace format".into());
    }
    Ok(db)
}

fn decode_verified_bytes(digest: &str, bytes: Option<Vec<u8>>) -> Result<Vec<u8>, String> {
    let bytes = bytes.ok_or_else(|| format!("Missing retained object: object:{digest}"))?;
    if ai_personas::store::sha256_bytes(&bytes) != digest {
        return Err("retained object digest mismatch".into());
    }
    Ok(bytes)
}

fn read_verified_object_bytes(db: &Connection, digest: &str) -> Result<Vec<u8>, String> {
    let mut stmt = db
        .prepare_cached("SELECT bytes FROM objects WHERE digest=?1")
        .map_err(|e| e.to_string())?;
    let bytes: Option<Vec<u8>> = stmt
        .query_row([digest], |r| r.get::<_, Vec<u8>>(0))
        .optional()
        .map_err(|e| e.to_string())?;
    decode_verified_bytes(digest, bytes)
}

fn load_or_get_package(
    db: &Connection,
    digest: &str,
    owner: &str,
    contract: &FeatureContract,
    packages: &mut HashMap<String, (Arc<ModelPackage>, String)>,
    arch_by_package: &mut BTreeMap<String, portrait::ArchSummary>,
) -> Result<(Arc<ModelPackage>, String), String> {
    if let Some((pkg, numerical)) = packages.get(digest) {
        if pkg.persona != owner {
            return Err("Choose a canonical character package owned by this persona".into());
        }
        return Ok((Arc::clone(pkg), numerical.clone()));
    }
    let bytes = read_verified_object_bytes(db, digest)?;
    let pkg: ModelPackage = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if pkg.persona != owner || pkg.digest()? != digest {
        return Err("Choose a canonical character package owned by this persona".into());
    }
    let numerical = pkg.numerical_digest(contract)?;
    let arch = portrait::ArchSummary::from_package(&pkg, contract);
    let pkg = Arc::new(pkg);
    packages.insert(digest.to_owned(), (Arc::clone(&pkg), numerical.clone()));
    arch_by_package.insert(format!("object:{digest}"), arch);
    Ok((pkg, numerical))
}

pub(super) fn collect_missing_arch(
    db: &Connection,
    report: &Atlas,
    contract: &FeatureContract,
    cached_arch: Option<&BTreeMap<String, portrait::ArchSummary>>,
    known_arch_packages: &BTreeSet<String>,
) -> BTreeMap<String, portrait::ArchSummary> {
    let mut extra = BTreeMap::new();
    for entry in &report.people {
        let model::Reading::Available { epochs, .. } = &entry.reading else {
            continue;
        };
        for ep in epochs {
            if cached_arch.is_some_and(|m| m.contains_key(&ep.package))
                || known_arch_packages.contains(&ep.package)
                || extra.contains_key(&ep.package)
            {
                continue;
            }
            let Some(digest) = ep.package.strip_prefix("object:") else {
                continue;
            };
            let Ok(bytes) = read_verified_object_bytes(db, digest) else {
                continue;
            };
            let Ok(pkg) = serde_json::from_slice::<ModelPackage>(&bytes) else {
                continue;
            };
            if pkg.persona == entry.owner && pkg.digest().ok().as_deref() == Some(digest) {
                extra.insert(
                    ep.package.clone(),
                    portrait::ArchSummary::from_package(&pkg, contract),
                );
            }
        }
    }
    extra
}

struct PersonaHeadRow {
    id: String,
    head_rev: i64,
    head_digest: String,
    head_bytes: Option<Vec<u8>>,
    version_head_digest: Option<String>,
    origin_digest: Option<String>,
    origin_bytes: Option<Vec<u8>>,
}

struct ModelChangeRow {
    seq: i64,
    digest: String,
    invocation: Option<String>,
}

impl LoadedAtlasModels {
    pub(super) fn persona_origin(&self, owner: &str) -> Option<&PersonaOrigin> {
        self.people
            .iter()
            .find(|p| p.owner == owner)
            .and_then(|p| match &p.reading {
                LoadedPersonaReading::Pending { profile }
                | LoadedPersonaReading::Available { profile, .. } => Some(&profile.persona_origin),
                LoadedPersonaReading::Unavailable { .. } => None,
            })
    }

    pub(super) fn load(
        db: &Connection,
        identities: Vec<String>,
        contract: &FeatureContract,
    ) -> Result<Self, String> {
        let contract_digest = contract.digest()?;

        // 1. Fetch all persona heads + origin revision 1 in a single pass.
        let persona_rows: Vec<PersonaHeadRow> = {
            let mut stmt = db
                .prepare(
                    "SELECT
                        h.id,
                        h.revision,
                        h.digest,
                        ho.bytes,
                        v_head.digest,
                        v_orig.digest,
                        oo.bytes
                     FROM heads h
                     LEFT JOIN objects ho ON ho.digest = h.digest
                     LEFT JOIN versions v_head
                        ON v_head.kind = 'persona' AND v_head.id = h.id AND v_head.revision = h.revision
                     LEFT JOIN versions v_orig
                        ON v_orig.kind = 'persona' AND v_orig.id = h.id AND v_orig.revision = 1
                     LEFT JOIN objects oo ON oo.digest = v_orig.digest
                     WHERE h.kind = 'persona'
                     ORDER BY h.id",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(PersonaHeadRow {
                        id: r.get(0)?,
                        head_rev: r.get(1)?,
                        head_digest: r.get(2)?,
                        head_bytes: r.get(3)?,
                        version_head_digest: r.get(4)?,
                        origin_digest: r.get(5)?,
                        origin_bytes: r.get(6)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| e.to_string())?
        };

        // 2. Fetch all model_changed events across ALL personas in ONE events scan.
        let mut changes_by_actor: BTreeMap<String, Vec<ModelChangeRow>> = BTreeMap::new();
        {
            let mut stmt = db
                .prepare(
                    "SELECT seq, actor, digest, invocation FROM events WHERE kind='model_changed' ORDER BY actor, seq ASC",
                )
                .map_err(|e| e.to_string())?;
            let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
            while let Some(r) = rows.next().map_err(|e| e.to_string())? {
                let seq: i64 = r.get(0).map_err(|e| e.to_string())?;
                let actor: String = r.get(1).map_err(|e| e.to_string())?;
                let digest: String = r.get(2).map_err(|e| e.to_string())?;
                let invocation: Option<String> = r.get(3).map_err(|e| e.to_string())?;
                changes_by_actor.entry(actor).or_default().push(ModelChangeRow {
                    seq,
                    digest,
                    invocation,
                });
            }
        }

        // 3. Verify each persona's profile & epoch history, reading each distinct
        //    ModelPackage ONCE and precomputing numerical_digest + ArchSummary ONCE.
        let mut packages: HashMap<String, (Arc<ModelPackage>, String)> = HashMap::new();
        let mut arch_by_package: BTreeMap<String, portrait::ArchSummary> = BTreeMap::new();
        let mut people = Vec::with_capacity(persona_rows.len());

        for row in persona_rows {
            let owner = row.id.clone();
            let reading = Self::build_persona_reading(
                db,
                row,
                changes_by_actor.get(&owner).map(Vec::as_slice).unwrap_or(&[]),
                contract,
                &mut packages,
                &mut arch_by_package,
            )
            .unwrap_or_else(|reason| LoadedPersonaReading::Unavailable { reason });
            people.push(LoadedPersona { owner, reading });
        }

        Ok(Self {
            identities,
            contract_digest,
            people,
            arch_by_package,
        })
    }

    fn build_persona_reading(
        db: &Connection,
        row: PersonaHeadRow,
        changes: &[ModelChangeRow],
        contract: &FeatureContract,
        packages: &mut HashMap<String, (Arc<ModelPackage>, String)>,
        arch_by_package: &mut BTreeMap<String, portrait::ArchSummary>,
    ) -> Result<LoadedPersonaReading, String> {
        let head_bytes = decode_verified_bytes(&row.head_digest, row.head_bytes)?;
        let now: Persona = serde_json::from_slice(&head_bytes).map_err(|e| e.to_string())?;
        let orig_digest = row.origin_digest.ok_or_else(|| {
            format!(
                "No retained version matches exact reference persona:{}@1",
                row.id
            )
        })?;
        let orig_bytes = decode_verified_bytes(&orig_digest, row.origin_bytes)?;
        let seed: Persona = serde_json::from_slice(&orig_bytes).map_err(|e| e.to_string())?;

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

        if row.version_head_digest.as_deref() != Some(row.head_digest.as_str())
            || now.id != row.id
            || seed.id != row.id
            || origin_conflict
            || !valid_seed_state
            || seed.seed != now.seed
            || seed.seed_author != now.seed_author
        {
            return Err("Identity or starting profile differs from its retained record".into());
        }

        let profile = LoadedProfile {
            label: now.label,
            identity: format!("persona:{}@{}", row.id, row.head_rev),
            origin: format!("persona:{}@1", row.id),
            seed: seed.seed,
            seed_author: seed.seed_author,
            persona_origin,
        };

        let mut epochs =
            Vec::with_capacity(changes.len() + usize::from(imported_compass.is_some()));
        let mut previous: Option<String> = None;
        if let Some((pkg_digest, import_source)) = imported_compass {
            let (pkg, numerical) = load_or_get_package(
                db,
                pkg_digest,
                &row.id,
                contract,
                packages,
                arch_by_package,
            )?;
            let reason = if import_source.trim().is_empty() {
                "Imported pre-existing compass weights at Epoch 1.".to_owned()
            } else {
                format!("Imported pre-existing compass weights from {import_source} at Epoch 1.")
            };
            epochs.push(LoadedEpoch {
                epoch: 1,
                kind: "imported_compass".to_owned(),
                change: format!("persona:{}@1", row.id),
                decision: format!("persona:{}@1", row.id),
                reason,
                package: format!("object:{pkg_digest}"),
                numerical,
                model: pkg,
            });
            previous = Some(pkg_digest.to_owned());
        }
        for change in changes {
            let call = change
                .invocation
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Model switch lacks invocation".to_owned())?;
            let event_bytes = read_verified_object_bytes(db, &change.digest)?;
            let event: Value = serde_json::from_slice(&event_bytes).map_err(|e| e.to_string())?;

            if let Some((pkg_digest, _)) = imported_compass {
                if epochs.len() == 1
                    && event["epoch"].as_u64() == Some(1)
                    && event["model"].as_str() == Some(pkg_digest)
                {
                    if let Some(reason) = event["choice"]["reason"]
                        .as_str()
                        .filter(|r| !r.trim().is_empty())
                    {
                        epochs[0].reason = reason.to_owned();
                    }
                    epochs[0].change = format!("experience:event-{}@1", change.seq);
                    epochs[0].decision = format!("experience:{call}@1");
                    continue;
                }
            }

            let epoch = epochs.len() as u64 + 1;
            if event["epoch"].as_u64() != Some(epoch) {
                return Err("Model switches do not form one continuous adoption history".into());
            }
            if let Some(prev_val) = event.get("previous_package") {
                let matches = match previous.as_deref() {
                    Some(prev) => prev_val.as_str() == Some(prev),
                    None => prev_val.is_null(),
                };
                if !matches {
                    return Err("Model switches do not form one continuous adoption history".into());
                }
            }
            let model_digest = event["model"]
                .as_str()
                .ok_or_else(|| "Missing activated character".to_owned())?;
            let choice = &event["choice"];
            let kind = match choice["kind"].as_str() {
                Some("activate") => {
                    let expected_matches = match (choice.get("expected_model"), previous.as_deref()) {
                        (Some(v), Some(p)) => {
                            v.as_str().map(|s| s.strip_prefix("object:").unwrap_or(s)) == Some(p)
                        }
                        (Some(v), None) => v.is_null(),
                        (None, None) => true,
                        (None, Some(_)) => false,
                    };
                    if !expected_matches {
                        return Err(
                            "Model switches do not form one continuous adoption history".into(),
                        );
                    }
                    if previous.is_none() {
                        "initial_activation"
                    } else {
                        "activation"
                    }
                }
                Some("rollback") => {
                    let expected_model = choice["expected_model"]
                        .as_str()
                        .map(|s| s.strip_prefix("object:").unwrap_or(s));
                    let target_model = choice["model"]
                        .as_str()
                        .map(|s| s.strip_prefix("object:").unwrap_or(s));
                    if previous.is_none()
                        || expected_model != previous.as_deref()
                        || target_model != Some(model_digest)
                    {
                        return Err(
                            "Model switches do not form one continuous adoption history".into(),
                        );
                    }
                    "rollback"
                }
                _ => {
                    return Err(
                        "The accepted model choice does not establish this transition".into(),
                    );
                }
            };
            let reason = choice["reason"]
                .as_str()
                .ok_or_else(|| "Model switch lacks reason".to_owned())?
                .to_owned();

            let (pkg, numerical) = load_or_get_package(
                db,
                model_digest,
                &row.id,
                contract,
                packages,
                arch_by_package,
            )?;
            if let Some(recorded_num) = event.get("numerical").and_then(Value::as_str) {
                if recorded_num != numerical.as_str() {
                    return Err(
                        "Model change numerical fingerprints differ from the retained packages"
                            .into(),
                    );
                }
            }

            epochs.push(LoadedEpoch {
                epoch,
                kind: kind.to_owned(),
                change: format!("experience:event-{}@1", change.seq),
                decision: format!("experience:{call}@1"),
                reason,
                package: format!("object:{model_digest}"),
                numerical,
                model: pkg,
            });
            previous = Some(model_digest.to_owned());
        }

        if now.model != previous || now.epoch != epochs.len() as u64 {
            return Err("Active identity differs from its recorded model switches".into());
        }

        Ok(if epochs.is_empty() {
            LoadedPersonaReading::Pending { profile }
        } else {
            LoadedPersonaReading::Available { profile, epochs }
        })
    }

    fn evaluate(&self, inputs: &Values) -> Result<Atlas, String> {
        let contract = standard_contract();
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
        appraisal.validate(contract)?;

        let mut people = Vec::with_capacity(self.people.len());
        let mut eval_cache: HashMap<&str, Values> = HashMap::new();
        for person in &self.people {
            let reading = match &person.reading {
                LoadedPersonaReading::Pending { profile } => model::Reading::Pending {
                    profile: profile.to_profile(),
                },
                LoadedPersonaReading::Unavailable { reason } => model::Reading::Unavailable {
                    reason: reason.clone(),
                },
                LoadedPersonaReading::Available { profile, epochs } => {
                    let mut out_epochs = Vec::with_capacity(epochs.len());
                    let mut failure_reason = None;
                    for ep in epochs {
                        let inclinations =
                            if let Some(cached) = eval_cache.get(ep.package.as_str()) {
                                cached.clone()
                            } else {
                                match ep.model.evaluate(contract, &appraisal) {
                                    Ok(eval) => {
                                        let vals = eval.inclinations();
                                        eval_cache.insert(ep.package.as_str(), vals.clone());
                                        vals
                                    }
                                    Err(err) => {
                                        failure_reason = Some(err);
                                        break;
                                    }
                                }
                            };
                        out_epochs.push(model::Epoch {
                            epoch: ep.epoch,
                            kind: ep.kind.clone(),
                            change: ep.change.clone(),
                            decision: ep.decision.clone(),
                            reason: ep.reason.clone(),
                            package: ep.package.clone(),
                            numerical: ep.numerical.clone(),
                            inclinations,
                        });
                    }
                    match failure_reason {
                        Some(reason) => model::Reading::Unavailable { reason },
                        None => model::Reading::Available {
                            profile: profile.to_profile(),
                            epochs: out_epochs,
                        },
                    }
                }
            };
            people.push(model::Entry {
                owner: person.owner.clone(),
                reading,
            });
        }

        Ok(Atlas {
            inputs: inputs.clone(),
            contract: self.contract_digest.clone(),
            source: None,
            people,
            scope: "Local forward arithmetic on one shared input, not an observed decision, quality score or evidence of beneficial maturation.",
        })
    }

    pub(super) fn evaluate_for_inputs(
        &self,
        inputs: &Values,
        should_auto_probe: bool,
    ) -> (Values, Option<&'static str>, Result<Atlas, String>) {
        match self.evaluate(inputs) {
            Err(error) => (inputs.clone(), None, Err(error)),
            Ok(base_report) => {
                let mut chosen: Option<(Values, &'static str, Atlas, usize, f64)> = None;
                if should_auto_probe {
                    let (has_evolved, base_rev, base_delta) =
                        atlas_evolution_signal(&base_report);
                    if has_evolved && base_rev == 0 && base_delta < 1e-4_f64 {
                        for preset in SCENARIO_PRESETS.iter().skip(1) {
                            let pv = preset_values(preset.inputs);
                            if let Ok(probe_report) = self.evaluate(&pv) {
                                let (_, rev, max_d) = atlas_evolution_signal(&probe_report);
                                if max_d >= 1e-4_f64 {
                                    let better = match &chosen {
                                        None => true,
                                        Some((_, _, _, best_rev, best_d)) => {
                                            rev > *best_rev
                                                || (rev == *best_rev
                                                    && max_d > *best_d + 1e-4_f64)
                                        }
                                    };
                                    if better {
                                        chosen = Some((
                                            pv,
                                            preset.label,
                                            probe_report,
                                            rev,
                                            max_d,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some((best_inputs, best_label, best_report, _, _)) = chosen {
                    (best_inputs, Some(best_label), Ok(best_report))
                } else {
                    (inputs.clone(), None, Ok(base_report))
                }
            }
        }
    }
}
