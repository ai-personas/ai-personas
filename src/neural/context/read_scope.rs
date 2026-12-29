//! Keep raw-object aliases from bypassing scoped history and note reads.
//! This is a structured-tool boundary, not an operating-system sandbox.
use super::*;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;

fn unavailable(reference: &str) -> Box<dyn std::error::Error + Send + Sync> {
    failure(format!("Reference {reference} is unavailable in this persona's read scope. Ask its author to share the exact record or the needed material explicitly."))
}

fn owner<'a>(kind: &str, body: &'a Value) -> Option<&'a str> {
    match kind {
        "provider_completion" => body["actor"].as_str(),
        "participation" => body["persona"].as_str(),
        "persona" => body["id"].as_str(),
        "character_use"
        | "decision_effects"
        | "relationship"
        | "candidate"
        | "development"
        | "assessment"
        | "adoption" => body["owner"].as_str(),
        _ => None,
    }
}
fn denied_to_personas(kind: &str) -> bool {
    matches!(
        kind,
        "config"
            | "operator_request"
            | "operator_render"
            | "run_finish"
            | "configuration_change"
            | "lane_c_reconciliation"
            | "restoration"
            | "persona_retirement"
            | "homeostasis.friction"
            | "homeostasis.proposal"
    )
}
fn private_vault(kind: &str) -> bool {
    matches!(
        kind,
        "persona" | "candidate" | "development" | "assessment" | "adoption"
    )
}
fn internal(kind: &str) -> bool {
    matches!(
        kind,
        "provider_completion" | "participation" | "character_use" | "decision_effects"
    )
}
fn work_scoped(kind: &str) -> bool {
    matches!(kind, "project_view" | "command_run")
}
fn control_allowed_for_actor(
    db: &rusqlite::Connection,
    scope: &str,
    actor: &str,
) -> Result<bool> {
    if matches!(scope, "global" | "admission") {
        return Ok(true);
    }
    if let Some(target_actor) = scope.strip_prefix("persona:") {
        return Ok(!target_actor.is_empty() && target_actor == actor);
    }
    if let Some(work) = scope.strip_prefix("work:") {
        return if work.is_empty() {
            Ok(false)
        } else {
            actor_authorized_for_work_object(db, work, actor, i64::MAX)
        };
    }
    Ok(false)
}
fn record_work<'a>(kind: &str, id: &'a str, body: Option<&'a Value>) -> Option<&'a str> {
    body.and_then(|b| b["work"].as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (kind == "project_view")
                .then(|| id.rsplit_once('/').map(|(work, _)| work))
                .flatten()
                .filter(|s| !s.is_empty())
        })
}
fn actor_in_birth(db: &rusqlite::Connection, actor: &str) -> Result<bool> {
    let Some(record) = store::head(db, "persona", actor)? else {
        return Ok(false);
    };
    Ok(record.body.get("model").is_none_or(Value::is_null))
}
fn published(db: &rusqlite::Connection, author: &str, digest: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM versions v JOIN objects o ON o.digest=v.digest
         WHERE v.kind='asset'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT),'$.owner')=?1
           AND json_extract(CAST(o.bytes AS TEXT),'$.blob')=?2)",
    )?;
    Ok(stmt.query_row(params![author, digest], |r| r.get(0))?)
}
fn shared(db: &rusqlite::Connection, author: &str, actor: &str, reference: &str, digest: &str) -> Result<bool> {
    Ok(super::super::relationships::disclosure(db,author,actor,reference)?.is_some()
        || published(db,author,digest)?)
}

pub(in crate::neural) fn lookup(db: &rusqlite::Connection, actor: Option<&str>, reference: &str) -> Result<()> {
    let Some(actor) = actor else {
        return Ok(());
    };
    let Some((kind, tail)) = reference.split_once(':') else {
        return Ok(());
    };
    if denied_to_personas(kind) {
        return Err(unavailable(reference));
    }
    if !internal(kind)
        && !private_vault(kind)
        && !work_scoped(kind)
        && kind != "relationship"
        && kind != "control"
    {
        return Ok(());
    }
    let Some((id, revision)) = tail.rsplit_once('@') else {
        return Ok(());
    };
    let Ok(revision) = revision.parse::<i64>() else {
        return Ok(());
    };
    if reference != format!("{kind}:{id}@{revision}") {
        return Err(failure("Use a canonical exact reference copied from discovery"));
    }
    let exists: bool = {
        let mut stmt = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM versions WHERE kind=?1 AND id=?2 AND revision=?3)",
        )?;
        stmt.query_row(params![kind, id, revision], |r| r.get(0))?
    };
    if exists {
        Ok(())
    } else if kind == "persona" && (id.starts_with("candidate-") || actor_in_birth(db, actor)?) {
        Err(failure(format!(
            "No persona record matches {reference}; candidate handles use prefix candidate:<id>@1, not persona:"
        )))
    } else {
        Err(unavailable(reference))
    }
}

pub(in crate::neural) fn record(db: &rusqlite::Connection, actor: Option<&str>, record: &store::Record) -> Result<()> {
    let Some(actor) = actor else {
        return Ok(());
    };
    let kind = record.reference.kind.as_str();
    let handle = record.reference.handle();
    if denied_to_personas(kind) {
        return Err(unavailable(&handle));
    }
    if kind == "control" {
        let scope = record.body["scope"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(record.reference.id.as_str());
        return if control_allowed_for_actor(db, scope, actor)? {
            Ok(())
        } else {
            Err(unavailable(&handle))
        };
    }
    if work_scoped(kind) {
        let allowed = match record_work(kind, &record.reference.id, Some(&record.body)) {
            Some(work) => store::is_accepted_participant(db, work, actor)?,
            None => false,
        };
        return if allowed {
            Ok(())
        } else {
            Err(unavailable(&handle))
        };
    }
    if !internal(kind) && !private_vault(kind) && kind != "relationship" {
        return Ok(());
    }
    let author = owner(kind, &record.body).ok_or_else(|| unavailable(&handle))?;
    if actor == author {
        return Ok(());
    }
    let allowed = match kind {
        "relationship" => {
            super::super::relationships::disclosure(db, author, actor, &handle)?.is_some()
        }
        k if private_vault(k) => false,
        _ => shared(db, author, actor, &handle, &record.reference.digest)?,
    };
    if allowed {
        Ok(())
    } else {
        Err(unavailable(&handle))
    }
}

fn is_work_scoped_tool(tool: &str) -> bool {
    matches!(
        tool,
        "web.search"
            | "web.browse"
            | "web.fetch"
            | "command.local"
            | "command.run"
            | "asset.import"
            | "workcell.dispatch"
    ) || tool.starts_with("workspace.")
}

fn actor_accepted_at_seq(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    seq: i64,
) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(
            SELECT 1 FROM events accepted
            JOIN objects accept_body ON accept_body.digest = accepted.digest
            WHERE accepted.work = ?1
              AND accepted.actor = ?2
              AND accepted.kind = 'invitation_response'
              AND accepted.seq <= ?3
              AND json_valid(CAST(accept_body.bytes AS TEXT))
              AND json_type(CAST(accept_body.bytes AS TEXT), '$.accept') = 'true'
              AND NOT EXISTS (
                  SELECT 1 FROM events ended
                  WHERE ended.work = ?1
                    AND ended.actor = ?2
                    AND ended.kind IN ('participation_left', 'invitation_response')
                    AND ended.seq > accepted.seq
                    AND ended.seq <= ?3
              )
              AND NOT EXISTS (
                  SELECT 1 FROM events ended
                  WHERE ended.work = ?1
                    AND ended.target = ?2
                    AND ended.kind IN ('invitation', 'persona_retired')
                    AND ended.seq > accepted.seq
                    AND ended.seq <= ?3
              )
              AND NOT EXISTS (
                  SELECT 1 FROM events ended
                  WHERE ended.work = ?1
                    AND ended.kind = 'activity_dissolved'
                    AND ended.seq > accepted.seq
                    AND ended.seq <= ?3
              )
        )",
    )?;
    Ok(stmt.query_row(params![work, actor, seq], |r| r.get(0))?)
}

/// True when `actor` accepted an invitation in `work` prior to an
/// `activity_dissolved` event without subsequently leaving, declining, or
/// being re-invited/retired before that dissolution.
fn actor_accepted_before_dissolution(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(
            SELECT 1 FROM events dissolved
            JOIN events accepted ON accepted.work = dissolved.work
            JOIN objects accept_body ON accept_body.digest = accepted.digest
            WHERE dissolved.work = ?1
              AND dissolved.kind = 'activity_dissolved'
              AND accepted.actor = ?2
              AND accepted.kind = 'invitation_response'
              AND accepted.seq < dissolved.seq
              AND json_valid(CAST(accept_body.bytes AS TEXT))
              AND json_type(CAST(accept_body.bytes AS TEXT), '$.accept') = 'true'
              AND NOT EXISTS (
                  SELECT 1 FROM events ended
                  WHERE ended.work = ?1
                    AND ended.actor = ?2
                    AND ended.kind IN ('participation_left', 'invitation_response')
                    AND ended.seq > accepted.seq
                    AND ended.seq < dissolved.seq
              )
              AND NOT EXISTS (
                  SELECT 1 FROM events ended
                  WHERE ended.work = ?1
                    AND ended.target = ?2
                    AND ended.kind IN ('invitation', 'persona_retired')
                    AND ended.seq > accepted.seq
                    AND ended.seq < dissolved.seq
              )
              AND NOT EXISTS (
                  SELECT 1 FROM events earlier_dissolved
                  WHERE earlier_dissolved.work = ?1
                    AND earlier_dissolved.kind = 'activity_dissolved'
                    AND earlier_dissolved.seq > accepted.seq
                    AND earlier_dissolved.seq < dissolved.seq
              )
        )",
    )?;
    Ok(stmt.query_row(params![work, actor], |r| r.get(0))?)
}

/// Authorize work-scoped objects (such as shared `recent_web_evidence` captures)
/// when `actor` is an active invited or accepted participant in `work`, was
/// accepted in `work` at `source_event_seq`, or was accepted before dissolution.
fn actor_authorized_for_work_object(
    db: &rusqlite::Connection,
    work: &str,
    actor: &str,
    source_event_seq: i64,
) -> Result<bool> {
    if let Some(part) = store::head(db, "participation", &format!("{work}/{actor}"))? {
        let declined = part.body["declined"].as_bool() == Some(true);
        let departed = !part.body["departure"].is_null();
        let closed = !part.body["closed_by_activity"].is_null();
        if !declined && !departed && !closed {
            return Ok(true);
        }
        if !declined
            && !departed
            && closed
            && (part.body["accepted"].as_bool() == Some(true)
                || actor_accepted_before_dissolution(db, work, actor)?)
        {
            return Ok(true);
        }
    }
    actor_accepted_at_seq(db, work, actor, source_event_seq)
}

struct EventRowRef<'a> {
    work: &'a str,
    seq: i64,
    actor: &'a str,
    target: &'a str,
    kind: &'a str,
    invocation: Option<&'a str>,
}

struct EventResultWrapperRow {
    seq: i64,
    work: String,
    actor: String,
    target: String,
    kind: String,
    invocation: Option<String>,
    tool: Option<String>,
}

enum SniffTag {
    Str,
    U64,
    Array,
    Object,
    Other,
}

impl<'de> Deserialize<'de> for SniffTag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct TagVisitor;
        impl<'de> Visitor<'de> for TagVisitor {
            type Value = SniffTag;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(SniffTag::Other)
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(if v >= 0 { SniffTag::U64 } else { SniffTag::Other })
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(SniffTag::U64)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(SniffTag::Other)
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(SniffTag::Str)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(SniffTag::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(SniffTag::Array)
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(SniffTag::Object)
            }
        }
        deserializer.deserialize_any(TagVisitor)
    }
}

struct SniffShortStr(Option<String>);

impl<'de> Deserialize<'de> for SniffShortStr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct StrVisitor;
        impl<'de> Visitor<'de> for StrVisitor {
            type Value = SniffShortStr;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(SniffShortStr(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(SniffShortStr(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(SniffShortStr(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(SniffShortStr(None))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(SniffShortStr((v.len() <= 256).then(|| v.to_owned())))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(SniffShortStr(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(SniffShortStr(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(SniffShortStr(None))
            }
        }
        deserializer.deserialize_any(StrVisitor)
    }
}

enum NestedEvalKey {
    Model,
    Contract,
    Appraisal,
    Outputs,
    Other,
}

impl<'de> Deserialize<'de> for NestedEvalKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = NestedEvalKey;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object key")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(match v {
                    "model" => NestedEvalKey::Model,
                    "contract" => NestedEvalKey::Contract,
                    "appraisal" => NestedEvalKey::Appraisal,
                    "outputs" => NestedEvalKey::Outputs,
                    _ => NestedEvalKey::Other,
                })
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

#[derive(Default)]
struct NestedEvalSniff {
    model: Option<String>,
    has_contract_str: bool,
    has_appraisal_obj: bool,
    has_outputs_obj: bool,
}

impl NestedEvalSniff {
    fn is_evaluation(&self) -> bool {
        self.model.is_some()
            && self.has_contract_str
            && self.has_appraisal_obj
            && self.has_outputs_obj
    }
}

impl<'de> Deserialize<'de> for NestedEvalSniff {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct EvalVisitor;
        impl<'de> Visitor<'de> for EvalVisitor {
            type Value = NestedEvalSniff;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(NestedEvalSniff::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(NestedEvalSniff::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(NestedEvalSniff::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(NestedEvalSniff::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(NestedEvalSniff::default())
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(NestedEvalSniff::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(NestedEvalSniff::default())
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = NestedEvalSniff::default();
                while let Some(key) = map.next_key::<NestedEvalKey>()? {
                    match key {
                        NestedEvalKey::Model => out.model = map.next_value::<SniffShortStr>()?.0,
                        NestedEvalKey::Contract => {
                            out.has_contract_str =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Str);
                        }
                        NestedEvalKey::Appraisal => {
                            out.has_appraisal_obj =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Object);
                        }
                        NestedEvalKey::Outputs => {
                            out.has_outputs_obj =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Object);
                        }
                        NestedEvalKey::Other => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(EvalVisitor)
    }
}

enum TopVaultKey {
    Persona,
    Contract,
    Parameters,
    HiddenUnits,
    Model,
    Appraisal,
    Outputs,
    ReplayProjection,
    Instructions,
    ConfigurationSha256,
    Result,
    Other,
}

impl<'de> Deserialize<'de> for TopVaultKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = TopVaultKey;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object key")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(match v {
                    "persona" => TopVaultKey::Persona,
                    "contract" => TopVaultKey::Contract,
                    "parameters" => TopVaultKey::Parameters,
                    "hidden_units" => TopVaultKey::HiddenUnits,
                    "model" => TopVaultKey::Model,
                    "appraisal" => TopVaultKey::Appraisal,
                    "outputs" => TopVaultKey::Outputs,
                    "replay_projection" => TopVaultKey::ReplayProjection,
                    "instructions" => TopVaultKey::Instructions,
                    "configuration_sha256" => TopVaultKey::ConfigurationSha256,
                    "result" => TopVaultKey::Result,
                    _ => TopVaultKey::Other,
                })
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

/// Zero-DOM streaming JSON sniffer that detects private vault payloads
/// (`ModelPackage`, `Evaluation`, `appraisal_selected` result wrappers, and
/// `persona.assess` `matched_input` blobs) at any payload size without
/// allocating a `serde_json::Value` tree.
#[derive(Default)]
struct VaultJsonSniff {
    persona: Option<String>,
    has_contract_str: bool,
    has_parameters_array: bool,
    has_hidden_units_u64: bool,
    model: Option<String>,
    has_appraisal_obj: bool,
    has_outputs_obj: bool,
    has_replay_projection_str: bool,
    has_instructions_str: bool,
    has_configuration_sha256_str: bool,
    nested_result_eval: NestedEvalSniff,
}

impl VaultJsonSniff {
    fn is_model_package(&self) -> bool {
        self.persona.is_some()
            && self.has_contract_str
            && self.has_parameters_array
            && self.has_hidden_units_u64
    }

    fn is_evaluation(&self) -> bool {
        self.model.is_some()
            && self.has_contract_str
            && self.has_appraisal_obj
            && self.has_outputs_obj
    }

    fn evaluation_model(&self) -> Option<&str> {
        if self.is_evaluation() {
            self.model.as_deref()
        } else if self.nested_result_eval.is_evaluation() {
            self.nested_result_eval.model.as_deref()
        } else {
            None
        }
    }

    fn is_matched_input(&self) -> bool {
        self.has_replay_projection_str
            && self.has_instructions_str
            && self.has_configuration_sha256_str
            && self.has_appraisal_obj
    }
}

impl<'de> Deserialize<'de> for VaultJsonSniff {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct SniffVisitor;
        impl<'de> Visitor<'de> for SniffVisitor {
            type Value = VaultJsonSniff;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(VaultJsonSniff::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(VaultJsonSniff::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(VaultJsonSniff::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(VaultJsonSniff::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(VaultJsonSniff::default())
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(VaultJsonSniff::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(VaultJsonSniff::default())
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = VaultJsonSniff::default();
                while let Some(key) = map.next_key::<TopVaultKey>()? {
                    match key {
                        TopVaultKey::Persona => out.persona = map.next_value::<SniffShortStr>()?.0,
                        TopVaultKey::Contract => {
                            out.has_contract_str =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Str);
                        }
                        TopVaultKey::Parameters => {
                            out.has_parameters_array =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Array);
                        }
                        TopVaultKey::HiddenUnits => {
                            out.has_hidden_units_u64 =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::U64);
                        }
                        TopVaultKey::Model => out.model = map.next_value::<SniffShortStr>()?.0,
                        TopVaultKey::Appraisal => {
                            out.has_appraisal_obj =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Object);
                        }
                        TopVaultKey::Outputs => {
                            out.has_outputs_obj =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Object);
                        }
                        TopVaultKey::ReplayProjection => {
                            out.has_replay_projection_str =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Str);
                        }
                        TopVaultKey::Instructions => {
                            out.has_instructions_str =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Str);
                        }
                        TopVaultKey::ConfigurationSha256 => {
                            out.has_configuration_sha256_str =
                                matches!(map.next_value::<SniffTag>()?, SniffTag::Str);
                        }
                        TopVaultKey::Result => {
                            out.nested_result_eval = map.next_value::<NestedEvalSniff>()?;
                        }
                        TopVaultKey::Other => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(SniffVisitor)
    }
}

fn event_visible_to_actor(
    db: &rusqlite::Connection,
    ev: &EventRowRef<'_>,
    actor: &str,
) -> Result<bool> {
    if denied_to_personas(ev.kind) {
        return Ok(false);
    }
    if (ev.actor == actor && ev.invocation.is_some()) || ev.target == actor {
        return Ok(true);
    }
    if ev.target == "user" && matches!(ev.kind, "reply" | "message") && ev.invocation.is_some() {
        let invited_in_work: bool = {
            let mut stmt = db.prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM events invitation
                    WHERE invitation.work = ?1
                      AND invitation.target = ?2
                      AND invitation.kind = 'invitation'
                )",
            )?;
            stmt.query_row(params![ev.work, actor], |r| r.get(0))?
        };
        if invited_in_work {
            return Ok(true);
        }
    }
    if ev.target == "*" {
        let invited: bool = {
            let mut stmt = db.prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM events invitation
                    WHERE invitation.work = ?1
                      AND invitation.target = ?2
                      AND invitation.kind = 'invitation'
                      AND invitation.seq <= ?3
                )",
            )?;
            stmt.query_row(params![ev.work, actor, ev.seq], |r| r.get(0))?
        };
        if invited {
            if matches!(
                ev.kind,
                "requirements_amended"
                    | "activity_dissolved"
                    | "activity_reopened"
                    | "invitation_response"
            ) {
                return Ok(true);
            }
            if actor_accepted_at_seq(db, ev.work, actor, ev.seq)? {
                return Ok(true);
            }
        }
        if matches!(ev.kind, "invitation_response" | "participation_left") {
            let notice_ref = format!("experience:event-{}@1", ev.seq);
            let mut stmt = db.prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM events notice
                    JOIN objects body ON body.digest = notice.digest
                    WHERE notice.target = ?1
                      AND notice.actor = ?2
                      AND notice.invocation IS ?3
                      AND notice.kind IN ('request_joined', 'request_declined', 'request_left')
                      AND json_valid(CAST(body.bytes AS TEXT))
                      AND json_extract(CAST(body.bytes AS TEXT), '$.source') = ?4
                )",
            )?;
            if stmt.query_row(params![actor, ev.actor, ev.invocation, notice_ref], |r| {
                r.get::<_, bool>(0)
            })? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn model_package_owner(db: &rusqlite::Connection, model_digest: &str) -> Result<Option<String>> {
    if let Ok(raw) = store::bytes_arc(db, model_digest) {
        if let Ok(sniff) = serde_json::from_slice::<VaultJsonSniff>(&raw) {
            if let Some(p) = sniff.persona.filter(|s| !s.is_empty()) {
                return Ok(Some(p));
            }
        }
    }
    let mut stmt = db.prepare_cached(
        "SELECT v.kind, v.id,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                     THEN json_extract(CAST(o.bytes AS TEXT), '$.owner') END
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind IN ('persona', 'candidate', 'adoption')
           AND json_valid(CAST(o.bytes AS TEXT))
           AND (json_extract(CAST(o.bytes AS TEXT), '$.model') = ?1
                OR json_extract(CAST(o.bytes AS TEXT), '$.wrapper_digest') = ?1
                OR json_extract(CAST(o.bytes AS TEXT), '$.prior_wrapper_digest') = ?1)
         LIMIT 1",
    )?;
    let found: Option<(String, String, Option<String>)> = stmt
        .query_row([model_digest], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    Ok(found.and_then(|(kind, id, owner)| {
        if kind == "persona" {
            Some(id)
        } else {
            owner
        }
    }))
}

fn appraisal_selected_event_actors(
    db: &rusqlite::Connection,
    digest: &str,
) -> Result<Vec<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT e.actor
         FROM events e
         JOIN objects o ON o.digest = e.digest
         WHERE e.kind = 'appraisal_selected'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT), '$.result') = 'object:' || ?1",
    )?;
    let rows = stmt
        .query_map([digest], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn vault_referenced_owners(db: &rusqlite::Connection, digest: &str) -> Result<Vec<String>> {
    let mut owners = Vec::new();
    let obj_ref = format!("object:{digest}");
    let mut stmt = db.prepare_cached(
        "SELECT v.kind, v.id,
                CASE WHEN json_valid(CAST(o.bytes AS TEXT))
                     THEN COALESCE(
                         json_extract(CAST(o.bytes AS TEXT), '$.owner'),
                         json_extract(CAST(o.bytes AS TEXT), '$.persona')
                     ) END,
                CAST(o.bytes AS TEXT)
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind IN ('persona', 'candidate', 'adoption', 'assessment', 'participation')
           AND instr(o.bytes, CAST(?1 AS BLOB)) > 0",
    )?;
    let rows = stmt
        .query_map([digest], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (kind, id, owner_opt, raw_json) in rows {
        let Ok(body) = serde_json::from_str::<Value>(&raw_json) else {
            continue;
        };
        let referenced = match kind.as_str() {
            "persona" => body["model"].as_str() == Some(digest),
            "candidate" => {
                body["model"].as_str() == Some(digest)
                    || body["predecessor"].as_str() == Some(digest)
                    || body["baseline"].as_str() == Some(obj_ref.as_str())
                    || body["candidate_baseline"].as_str() == Some(obj_ref.as_str())
            }
            "adoption" => {
                body["model"].as_str() == Some(digest)
                    || body["wrapper_digest"].as_str() == Some(digest)
                    || body["prior_wrapper_digest"].as_str() == Some(digest)
            }
            "participation" => {
                body["last_evaluation"].as_str() == Some(obj_ref.as_str())
                    || body["appraisal_use"]["evaluation"].as_str() == Some(obj_ref.as_str())
                    || body["appraisal_use"]["model"].as_str() == Some(digest)
            }
            "assessment" => {
                body["predecessor"].as_str() == Some(digest)
                    || body["active_model"].as_str() == Some(digest)
                    || body["baseline"].as_str() == Some(obj_ref.as_str())
                    || body["candidate_baseline"].as_str() == Some(obj_ref.as_str())
                    || body["observations"].as_array().is_some_and(|obs| {
                        obs.iter().any(|o| {
                            o["matched_input"].as_str() == Some(obj_ref.as_str())
                                || o["arms"].as_array().is_some_and(|arms| {
                                    arms.iter().any(|arm| {
                                        arm["evaluation"].as_str() == Some(obj_ref.as_str())
                                            || arm["model"].as_str() == Some(digest)
                                    })
                                })
                        })
                    })
            }
            _ => false,
        };
        if !referenced {
            continue;
        }
        if kind == "persona" {
            owners.push(id);
        } else if let Some(o) = owner_opt.filter(|s| !s.is_empty()) {
            owners.push(o);
        }
    }
    let mut inv_stmt = db.prepare_cached(
        "SELECT i.actor, CAST(s.bytes AS TEXT)
         FROM invocations i
         JOIN objects s ON s.digest = i.snapshot
         WHERE instr(s.bytes, CAST(?1 AS BLOB)) > 0",
    )?;
    let inv_rows = inv_stmt
        .query_map([&obj_ref], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (inv_actor, snap_json) in inv_rows {
        if let Ok(snap) = serde_json::from_str::<Value>(&snap_json) {
            if snap["purpose"] == "isolated_character_assessment"
                && snap["matched_input"].as_str() == Some(obj_ref.as_str())
            {
                owners.push(inv_actor);
            }
        }
    }
    Ok(owners)
}

/// A roster-only read carries its witness alongside the bytes, never inside them.
pub(in crate::neural) fn object(db: &rusqlite::Connection, actor: Option<&str>, digest: &str, reference: &str) -> Result<Option<Value>> {
    let Some(actor) = actor else {
        return Ok(None);
    };
    if !super::super::is_sha256_hex(digest) {
        return Err(failure(format!(
            "Malformed object reference {reference:?}: digest must be a 64-character lowercase hex SHA-256 hash (got {} chars; copy the exact object:<sha256> handle from a receipt or discovery result).",
            digest.len()
        )));
    }
    let obj_meta: Option<(String, i64)> = {
        let mut stmt =
            db.prepare_cached("SELECT media, length(bytes) FROM objects WHERE digest=?1")?;
        stmt.query_row([digest], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
    };
    // Internal split snapshot fields (e.g. `your_relationship_notes`, `development`,
    // `identity`) are strictly private runtime storage and unconditionally denied to personas.
    if obj_meta
        .as_ref()
        .is_some_and(|(media, _)| media == "application/vnd.ap.snap-field+json")
    {
        return Err(unavailable(reference));
    }
    let exists = obj_meta.is_some();
    let handles: Vec<(String, String, String)> = {
        let mut records = db.prepare_cached(
            "SELECT kind, id, revision FROM versions WHERE digest=?1
             AND kind IN (
                 'config','operator_request','operator_render','run_finish','configuration_change','lane_c_reconciliation','restoration','persona_retirement',
                 'homeostasis.friction','homeostasis.proposal',
                 'control',
                 'persona','candidate','development','assessment','adoption',
                 'project_view','command_run',
                 'relationship','provider_completion','participation','character_use','decision_effects'
             )",
        )?;
        let rows = records
            .query_map([digest], |r| {
                let kind: String = r.get(0)?;
                let id: String = r.get(1)?;
                let rev: i64 = r.get(2)?;
                Ok((kind.clone(), id.clone(), format!("{kind}:{id}@{rev}")))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    // Host configuration and operator control records are unconditionally denied to personas.
    if handles.iter().any(|(kind, _, _)| denied_to_personas(kind)) {
        return Err(unavailable(reference));
    }
    let mut protected = false;
    for (kind, id, handle) in handles {
        protected = true;
        if kind == "control" {
            let body_opt = if exists {
                store::exact(db, &handle).ok().map(|r| r.body)
            } else {
                None
            };
            let scope = body_opt
                .as_ref()
                .and_then(|b| b["scope"].as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(id.as_str());
            if control_allowed_for_actor(db, scope, actor)? {
                return Ok(None);
            }
            continue;
        }
        if work_scoped(&kind) {
            let body_opt = if exists {
                Some(store::exact(db, &handle)?.body)
            } else {
                None
            };
            if let Some(work) = record_work(&kind, &id, body_opt.as_ref()) {
                if store::is_accepted_participant(db, work, actor)? {
                    return Ok(None);
                }
            }
            continue;
        }
        let author_opt = if exists {
            let record = store::exact(db, &handle)?;
            owner(&record.reference.kind, &record.body).map(str::to_owned)
        } else if kind == "persona" {
            Some(id)
        } else {
            None
        };
        let author = author_opt.ok_or_else(|| unavailable(reference))?;
        if author == actor {
            return Ok(None);
        }
        let allowed = match kind.as_str() {
            k if private_vault(k) => false,
            "relationship" => {
                super::super::relationships::disclosure(db, &author, actor, &handle)?.is_some()
                    || super::super::relationships::disclosure(db, &author, actor, reference)?
                        .is_some()
            }
            _ => {
                shared(db, &author, actor, &handle, digest)?
                    || super::super::relationships::disclosure(db, &author, actor, reference)?
                        .is_some()
            }
        };
        if allowed {
            return Ok(None);
        }
    }
    // Primary indexed provenance lookup first (avoids unnecessary vault scans and
    // skips JSON parsing on non-JSON / oversized blobs).
    let prov_rows: Vec<(String, String, String, Option<String>, String, i64)> = {
        let mut stmt = db.prepare_cached(
            "SELECT work, actor, kind, tool, visibility, source_event_seq
             FROM object_provenance
             WHERE digest = ?1",
        )?;
        let rows = stmt
            .query_map([digest], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    // Protect raw ModelPackage, Evaluation, appraisal_selected result wrapper, and
    // persona.assess matched_input JSON blobs at ANY payload size using zero-DOM streaming
    // deserialization (no 256 KiB fail-open threshold).
    let is_json_blob = obj_meta.as_ref().is_some_and(|(media, _)| {
        media.starts_with("application/json") || media.ends_with("+json")
    });
    if is_json_blob {
        if let Ok(raw) = store::bytes_arc(db, digest) {
            if let Ok(sniff) = serde_json::from_slice::<VaultJsonSniff>(&raw) {
                if sniff.is_model_package() {
                    if sniff.persona.as_deref() == Some(actor) {
                        return Ok(None);
                    }
                    return Err(unavailable(reference));
                }
                if let Some(eval_model) = sniff.evaluation_model() {
                    if let Some(owner) = model_package_owner(db, eval_model)? {
                        if owner == actor {
                            return Ok(None);
                        }
                        return Err(unavailable(reference));
                    }
                    let ref_owners = vault_referenced_owners(db, digest)?;
                    if ref_owners.iter().any(|o| o == actor)
                        || appraisal_selected_event_actors(db, digest)?
                            .iter()
                            .any(|a| a == actor)
                    {
                        return Ok(None);
                    }
                    return Err(unavailable(reference));
                }
                if sniff.is_matched_input() {
                    let own_prov = prov_rows
                        .iter()
                        .any(|(_, prov_actor, _, _, _, _)| prov_actor == actor);
                    if own_prov
                        || vault_referenced_owners(db, digest)?
                            .iter()
                            .any(|o| o == actor)
                    {
                        return Ok(None);
                    }
                    return Err(unavailable(reference));
                }
            }
        }
    }
    // Skip expensive vault-reference table scan when `object_provenance` already confirms
    // non-vault `tool_output`/`work` provenance.
    let confirmed_non_vault_prov = !prov_rows.is_empty()
        && prov_rows.iter().all(|(_, _, kind, tool, vis, _)| {
            matches!(kind.as_str(), "tool_output" | "tool_result")
                && matches!(vis.as_str(), "work" | "public")
                && tool.as_deref() != Some("persona.assess")
        });
    if !confirmed_non_vault_prov {
        let ref_owners = vault_referenced_owners(db, digest)?;
        if !ref_owners.is_empty() {
            if ref_owners.iter().any(|o| o == actor) {
                return Ok(None);
            }
            return Err(unavailable(reference));
        }
    }
    let mut roster_works = BTreeSet::<String>::new();
    if !prov_rows.is_empty() {
        protected = true;
        for (prov_work, prov_actor, _prov_kind, prov_tool, visibility, source_event_seq) in
            &prov_rows
        {
            if prov_actor == actor {
                return Ok(None);
            }
            match visibility.as_str() {
                "public" => return Ok(None),
                "work" => {
                    if actor_authorized_for_work_object(db, prov_work, actor, *source_event_seq)? {
                        return Ok(None);
                    }
                    if shared(db, prov_actor, actor, reference, digest)? {
                        return Ok(None);
                    }
                }
                "private" => {
                    if shared(db, prov_actor, actor, reference, digest)? {
                        return Ok(None);
                    }
                }
                _ => {
                    if prov_tool.as_deref().is_some_and(is_work_scoped_tool)
                        && actor_authorized_for_work_object(
                            db,
                            prov_work,
                            actor,
                            *source_event_seq,
                        )?
                    {
                        return Ok(None);
                    }
                    if shared(db, prov_actor, actor, reference, digest)? {
                        return Ok(None);
                    }
                }
            }
        }
    }
    // Check `direct_events` even if `prov_rows` is non-empty (when `prov_rows` did not
    // grant access) so content-hash deduplication cannot shadow an otherwise visible event.
    let direct_events: Vec<(i64, String, String, String, String, Option<String>)> = {
        let mut stmt = db.prepare_cached(
            "SELECT e.seq, e.work, e.actor, e.target, e.kind, e.invocation
             FROM events e
             WHERE e.digest = ?1",
        )?;
        let rows = stmt
            .query_map([digest], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    if !direct_events.is_empty() {
        protected = true;
        for (seq, ev_work, ev_actor, target, kind, invocation) in &direct_events {
            if denied_to_personas(kind) {
                return Err(unavailable(reference));
            }
            if target == "user"
                && matches!(kind.as_str(), "reply" | "message")
                && invocation.is_some()
            {
                roster_works.insert(ev_work.clone());
            }
            let ev_ref = EventRowRef {
                work: ev_work,
                seq: *seq,
                actor: ev_actor,
                target,
                kind,
                invocation: invocation.as_deref(),
            };
            if event_visible_to_actor(db, &ev_ref, actor)? {
                return Ok(None);
            }
            if kind == "delegated_task_completed"
                && actor_authorized_for_work_object(db, ev_work, actor, *seq)?
            {
                return Ok(None);
            }
            if shared(db, ev_actor, actor, reference, digest)? {
                return Ok(None);
            }
        }
    }
    // Fall through to unindexed tool_result / appraisal_selected wrappers (guarded by json_valid())
    // whenever neither `object_provenance` nor `direct_events` granted access, so
    // cross-work content-hash deduplication cannot shadow an otherwise visible capture
    // and private `appraisal_selected` wrappers stay actor-isolated.
    {
        let event_wrappers: Vec<EventResultWrapperRow> = {
            let mut stmt = db.prepare_cached(
                "SELECT e.seq, e.work, e.actor, e.target, e.kind, e.invocation,
                        json_extract(CAST(o.bytes AS TEXT), '$.tool')
                 FROM events e
                 JOIN objects o ON o.digest = e.digest
                 WHERE e.kind IN ('tool_result', 'appraisal_selected')
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND json_extract(CAST(o.bytes AS TEXT), '$.result') = 'object:' || ?1",
            )?;
            let rows = stmt
                .query_map([digest], |r| {
                    Ok(EventResultWrapperRow {
                        seq: r.get(0)?,
                        work: r.get(1)?,
                        actor: r.get(2)?,
                        target: r.get(3)?,
                        kind: r.get(4)?,
                        invocation: r.get(5)?,
                        tool: r.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        if !event_wrappers.is_empty() {
            protected = true;
            for row in &event_wrappers {
                if row.actor == actor {
                    return Ok(None);
                }
                if row.kind == "appraisal_selected" {
                    continue;
                }
                if row.tool.as_deref().is_some_and(is_work_scoped_tool)
                    && actor_authorized_for_work_object(db, &row.work, actor, row.seq)?
                {
                    return Ok(None);
                }
                let ev_ref = EventRowRef {
                    work: &row.work,
                    seq: row.seq,
                    actor: &row.actor,
                    target: &row.target,
                    kind: &row.kind,
                    invocation: row.invocation.as_deref(),
                };
                if event_visible_to_actor(db, &ev_ref, actor)? {
                    return Ok(None);
                }
                if shared(db, &row.actor, actor, reference, digest)? {
                    return Ok(None);
                }
            }
        }
    }
    let web_cache_rows: Vec<(String, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT work, actor FROM web_cache WHERE receipt_digest = ?1",
        )?;
        let rows = stmt
            .query_map([digest], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (wc_work, wc_actor) in &web_cache_rows {
        protected = true;
        if wc_actor == actor
            || actor_authorized_for_work_object(db, wc_work, actor, i64::MAX)?
            || shared(db, wc_actor, actor, reference, digest)?
        {
            return Ok(None);
        }
    }
    let outbox_actors: Vec<String> = {
        let mut stmt = db.prepare_cached(
            "SELECT actor FROM outbox WHERE operation = ?1 OR result = ?1",
        )?;
        let rows = stmt
            .query_map([digest], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for ob_actor in &outbox_actors {
        protected = true;
        if ob_actor == actor || shared(db, ob_actor, actor, reference, digest)? {
            return Ok(None);
        }
    }
    let delegated_task_rows: Vec<(String, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT work, actor FROM delegated_tasks
             WHERE brief_digest = ?1 OR result_digest = ?1",
        )?;
        let rows = stmt
            .query_map([digest], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (task_work, task_actor) in &delegated_task_rows {
        protected = true;
        if task_actor == actor
            || actor_authorized_for_work_object(db, task_work, actor, i64::MAX)?
            || shared(db, task_actor, actor, reference, digest)?
        {
            return Ok(None);
        }
    }
    let consultation_rows: Vec<(String, Option<String>)> = {
        let mut stmt = db.prepare_cached(
            "SELECT c.target_actor, t.actor
             FROM delegated_consultations c
             LEFT JOIN delegated_tasks t ON t.task_id = c.task_id
             WHERE c.question_digest = ?1 OR c.answer_digest = ?1",
        )?;
        let rows = stmt
            .query_map([digest], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (target_actor, task_actor) in &consultation_rows {
        protected = true;
        if target_actor == actor
            || task_actor.as_deref() == Some(actor)
            || shared(db, target_actor, actor, reference, digest)?
        {
            return Ok(None);
        }
        if let Some(ta) = task_actor.as_deref() {
            if shared(db, ta, actor, reference, digest)? {
                return Ok(None);
            }
        }
    }
    let authors: Vec<String> = {
        let mut calls=db.prepare_cached("SELECT actor FROM invocations WHERE snapshot=?1 OR response=?1 OR receipt=?1")?;
        let rows = calls.query_map([digest],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for author in &authors {
        protected=true;
        if author==actor || shared(db,author,actor,reference,digest)? {return Ok(None)}
    }
    if protected {
        if reference == format!("object:{digest}") {
            for work in &roster_works {
                if let Some(basis) = super::roster::witness(db, actor, work, reference)? { return Ok(Some(basis)); }
            }
        }
        return Err(unavailable(reference));
    }
    if !exists && !reference.starts_with("asset:") {
        let tombstone_actor: Option<String> = {
            let mut stmt = db.prepare_cached(
                "SELECT actor FROM deletion_tombstone WHERE digest = ?1",
            )?;
            stmt.query_row([digest], |r| r.get::<_, String>(0))
                .optional()?
        };
        if let Some(tomb_actor) = tombstone_actor {
            let tomb_allowed = tomb_actor == actor
                || matches!(tomb_actor.as_str(), "" | "operator" | "runtime")
                || published(db, &tomb_actor, digest)?
                || shared(db, &tomb_actor, actor, reference, digest)?;
            if !tomb_allowed {
                return Err(unavailable(reference));
            }
        } else {
            let known_version: bool = {
                let mut stmt =
                    db.prepare_cached("SELECT EXISTS(SELECT 1 FROM versions WHERE digest=?1)")?;
                stmt.query_row([digest], |r| r.get(0))?
            };
            if !known_version {
                return Err(unavailable(reference));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_active_participation(tx: &rusqlite::Connection, work: &str, actor: &str) -> Result<()> {
        store::write(
            tx,
            "participation",
            &format!("{work}/{actor}"),
            0,
            &json!({
                "work": work,
                "persona": actor,
                "accepted": true,
                "declined": false,
                "departure": Value::Null,
                "closed_by_activity": Value::Null,
                "cursor": 0,
                "turn": 1,
                "context": [],
                "tools": [],
                "continuation": {"kind": "ready", "purpose": "work"},
            }),
            None,
        )?;
        Ok(())
    }

    #[test]
    fn snap_field_media_is_unconditionally_denied_to_all_personas() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut st = store::Store::create(tmp.path(), |_| Ok(())).expect("create store");
        let payload = serde_json::to_vec(&json!({
            "your_relationship_notes": [{"about": "beta", "note": "private impression"}],
        }))
        .expect("serialize");
        let snap_field_digest = st
            .transaction(|tx| {
                store::put_bytes(tx, "application/vnd.ap.snap-field+json", &payload)
            })
            .expect("put snap-field");
        let obj_ref = format!("object:{snap_field_digest}");

        // Internal runtime reads (`actor == None`) remain allowed.
        assert!(object(&st.db, None, &snap_field_digest, &obj_ref).is_ok());

        // Any persona (same-actor or peer) is unconditionally denied.
        for actor in ["alpha", "beta"] {
            let err = object(&st.db, Some(actor), &snap_field_digest, &obj_ref)
                .expect_err("snap-field+json must be denied to personas");
            assert!(
                err.to_string().contains("unavailable in this persona's read scope"),
                "unexpected error for {actor}: {err}"
            );
        }
    }

    #[test]
    fn outbox_delegated_task_and_consultation_digests_enforce_read_scope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut st = store::Store::create(tmp.path(), |_| Ok(())).expect("create store");

        let (op_d, res_d, brief_d, q_d, ans_d) = st
            .transaction(|tx| {
                seed_active_participation(tx, "w1", "alpha")?;
                seed_active_participation(tx, "w1", "beta")?;
                seed_active_participation(tx, "w2", "gamma")?;

                let snap_d = store::put(tx, &json!({"snapshot": true}))?;
                tx.execute(
                    "INSERT INTO invocations VALUES('inv-1','w1','alpha','accepted',?1,?1,NULL,100,100)",
                    params![snap_d],
                )?;

                let op_d = store::put(tx, &json!({"id": "op1", "tool": "workspace.write", "input": {"path": "a.txt"}}))?;
                let res_d = store::put(tx, &json!({"ok": true, "internal_outbox_result": 1}))?;
                tx.execute(
                    "INSERT INTO outbox(id, invocation, ordinal, work, actor, operation, state, result)
                     VALUES('ob-1', 'inv-1', 0, 'w1', 'alpha', ?1, 'completed', ?2)",
                    params![op_d, res_d],
                )?;

                let brief_d = store::put(tx, &json!({"brief": "private workcell brief for w1"}))?;
                tx.execute(
                    "INSERT INTO delegated_tasks(
                        task_id, work, actor, invocation, outbox_id, surface, status,
                        brief_digest, result_digest, lease_token_hash, lease_expires_at,
                        revision, created, updated
                     ) VALUES('task-1', 'w1', 'alpha', 'inv-1', 'ob-1', 'claude', 'running', ?1, NULL, 'hash', 9999999999, 1, 100, 100)",
                    params![brief_d],
                )?;

                let q_d = store::put(tx, &json!({"question": "Clarify approach for alpha"}))?;
                let ans_d = store::put(tx, &json!({"reply": "Alpha private consultation reply"}))?;
                tx.execute(
                    "INSERT INTO delegated_consultations(
                        consultation_id, task_id, work, target_actor, question_digest,
                        question_event_seq, answer_digest, answer_invocation, status,
                        created, answered_at, expires_at
                     ) VALUES('cons-1', 'task-1', 'w1', 'alpha', ?1, NULL, ?2, 'inv-1', 'answered', 100, 101, 9999999999)",
                    params![q_d, ans_d],
                )?;

                Ok((op_d, res_d, brief_d, q_d, ans_d))
            })
            .expect("seed internal objects");

        // 1. outbox.operation & unshared outbox.result: same-actor allowed, cross-actor/cross-work denied.
        for d in [&op_d, &res_d] {
            let r = format!("object:{d}");
            assert!(object(&st.db, Some("alpha"), d, &r).is_ok());
            assert!(object(&st.db, Some("beta"), d, &r).is_err());
            assert!(object(&st.db, Some("gamma"), d, &r).is_err());
        }

        // 2. delegated_tasks.brief_digest: same-actor and same-work peer allowed, cross-work denied.
        let brief_ref = format!("object:{brief_d}");
        assert!(object(&st.db, Some("alpha"), &brief_d, &brief_ref).is_ok());
        assert!(object(&st.db, Some("beta"), &brief_d, &brief_ref).is_ok());
        assert!(object(&st.db, Some("gamma"), &brief_d, &brief_ref).is_err());

        // 3. delegated_consultations question_digest & answer_digest: target/task actor allowed,
        //    other peers and cross-work actors denied.
        for d in [&q_d, &ans_d] {
            let r = format!("object:{d}");
            assert!(object(&st.db, Some("alpha"), d, &r).is_ok());
            assert!(object(&st.db, Some("beta"), d, &r).is_err());
            assert!(object(&st.db, Some("gamma"), d, &r).is_err());
        }
    }

    #[test]
    fn appraisal_selected_wrapper_and_matched_input_are_actor_isolated() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut st = store::Store::create(tmp.path(), |_| Ok(())).expect("create store");

        let (eval_d, wrapper_d, orphan_wrapper_d, matched_d, unref_matched_d, arm_eval_d) = st
            .transaction(|tx| {
                seed_active_participation(tx, "w1", "alpha")?;
                seed_active_participation(tx, "w1", "beta")?;

                let model_d = store::put(
                    tx,
                    &json!({
                        "version": 1,
                        "persona": "alpha",
                        "contract": "c-std",
                        "predecessor": Value::Null,
                        "hidden_units": 0,
                        "parameters": [],
                        "intent": "alpha compass",
                        "evidence": [],
                    }),
                )?;
                let eval_body = json!({
                    "model": model_d,
                    "contract": "c-std",
                    "appraisal": {"features": {"urgency": {"value": 0.9, "evidence": []}}},
                    "outputs": {"care": 0.8},
                });
                let eval_d = store::put(tx, &eval_body)?;
                let wrapper_d = store::put(
                    tx,
                    &json!({
                        "evaluation": format!("object:{eval_d}"),
                        "result": eval_body,
                        "available_for_next_decision": true,
                    }),
                )?;
                store::event(
                    tx,
                    "w1",
                    "alpha",
                    "alpha",
                    "appraisal_selected",
                    &json!({
                        "method": "choose",
                        "choice": "contextual",
                        "result": format!("object:{wrapper_d}"),
                        "reason": "private appraisal",
                    }),
                    None,
                )?;

                // Even if the underlying model blob is absent, the `appraisal_selected` event
                // wrapper check still restricts access strictly to `alpha`.
                let missing_model_hex = "a".repeat(64);
                let orphan_wrapper_d = store::put(
                    tx,
                    &json!({
                        "evaluation": format!("object:{}", "b".repeat(64)),
                        "result": {
                            "model": missing_model_hex,
                            "contract": "c-std",
                            "appraisal": {"features": {}},
                            "outputs": {"care": 0.2},
                        },
                        "available_for_next_decision": true,
                    }),
                )?;
                store::event(
                    tx,
                    "w1",
                    "alpha",
                    "alpha",
                    "appraisal_selected",
                    &json!({
                        "method": "choose",
                        "choice": "contextual",
                        "result": format!("object:{orphan_wrapper_d}"),
                        "reason": "orphan model wrapper",
                    }),
                    None,
                )?;

                let matched_d = store::put(
                    tx,
                    &json!({
                        "data": {"situation": "private probe scenario"},
                        "instructions": "isolated probe instructions",
                        "appraisal": {"features": {}},
                        "replay_projection": "matched-replay-v1",
                        "configuration_sha256": "c".repeat(64),
                    }),
                )?;
                let unref_matched_d = store::put(
                    tx,
                    &json!({
                        "data": {"situation": "unreferenced probe scenario"},
                        "instructions": "isolated probe instructions",
                        "appraisal": {"features": {}},
                        "replay_projection": "matched-replay-v1",
                        "configuration_sha256": "d".repeat(64),
                    }),
                )?;
                let arm_eval_d = store::put(
                    tx,
                    &json!({
                        "model": model_d,
                        "contract": "c-std",
                        "appraisal": {"features": {"stakes": {"value": 0.7, "evidence": []}}},
                        "outputs": {"caution": 0.6},
                    }),
                )?;
                store::write(
                    tx,
                    "assessment",
                    "assess-1",
                    0,
                    &json!({
                        "owner": "alpha",
                        "candidate": "candidate:c1@1",
                        "predecessor": model_d,
                        "active_model": model_d,
                        "completed": true,
                        "observations": [{
                            "matched_input": format!("object:{matched_d}"),
                            "arms": [{"evaluation": format!("object:{arm_eval_d}"), "model": model_d}],
                        }],
                    }),
                    None,
                )?;

                Ok((
                    eval_d,
                    wrapper_d,
                    orphan_wrapper_d,
                    matched_d,
                    unref_matched_d,
                    arm_eval_d,
                ))
            })
            .expect("seed appraisal and assessment blobs");

        for d in [&eval_d, &wrapper_d, &orphan_wrapper_d, &matched_d, &arm_eval_d] {
            let r = format!("object:{d}");
            assert!(object(&st.db, None, d, &r).is_ok(), "runtime read {r}");
            assert!(object(&st.db, Some("alpha"), d, &r).is_ok(), "owner read {r}");
            assert!(
                object(&st.db, Some("beta"), d, &r).is_err(),
                "cross-actor beta must be blocked from {r}"
            );
        }
        let unref_ref = format!("object:{unref_matched_d}");
        assert!(object(&st.db, Some("beta"), &unref_matched_d, &unref_ref).is_err());
        assert!(object(&st.db, Some("alpha"), &unref_matched_d, &unref_ref).is_err());
    }

    #[test]
    fn oversized_model_package_and_evaluation_over_256kib_are_blocked_cross_actor() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut st = store::Store::create(tmp.path(), |_| Ok(())).expect("create store");

        let (big_model_d, big_eval_d) = st
            .transaction(|tx| {
                seed_active_participation(tx, "w1", "alpha")?;
                seed_active_participation(tx, "w1", "beta")?;

                // > 256 KiB ModelPackage JSON (unreferenced in `versions` to ensure streaming
                // JSON sniffing itself enforces isolation without any 256 KiB bypass).
                let pad_entries: Vec<Value> = (0..7_000)
                    .map(|i| json!({"coord": format!("entry-{i:04}"), "value": 0.123456789}))
                    .collect();
                let big_model_bytes = serde_json::to_vec(&json!({
                    "version": 1,
                    "contract": "c-std",
                    "hidden_units": 0,
                    "parameters": pad_entries,
                    "persona": "alpha",
                    "intent": "large model",
                }))
                .expect("serialize big model");
                assert!(
                    big_model_bytes.len() > 262_144,
                    "expected > 256 KiB model payload, got {}",
                    big_model_bytes.len()
                );
                let big_model_d = store::put_bytes(tx, "application/json", &big_model_bytes)?;

                // > 256 KiB Evaluation JSON.
                let big_eval_bytes = serde_json::to_vec(&json!({
                    "appraisal": {"notes": "x".repeat(280_000)},
                    "contract": "c-std",
                    "model": big_model_d,
                    "outputs": {"care": 0.5},
                }))
                .expect("serialize big eval");
                assert!(
                    big_eval_bytes.len() > 262_144,
                    "expected > 256 KiB evaluation payload, got {}",
                    big_eval_bytes.len()
                );
                let big_eval_d = store::put_bytes(tx, "application/json", &big_eval_bytes)?;

                Ok((big_model_d, big_eval_d))
            })
            .expect("seed oversized vault payloads");

        for d in [&big_model_d, &big_eval_d] {
            let r = format!("object:{d}");
            assert!(object(&st.db, Some("alpha"), d, &r).is_ok());
            assert!(
                object(&st.db, Some("beta"), d, &r).is_err(),
                "beta must be denied > 256 KiB vault payload {r}"
            );
        }
    }

    #[test]
    fn operator_render_run_finish_control_and_web_cache_enforce_read_scope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut st = store::Store::create(tmp.path(), |_| Ok(())).expect("create store");

        let (op_render_ref, run_finish_ref, ctrl_global_ref, ctrl_alpha_ref, ctrl_w1_ref, wc_d) = st
            .transaction(|tx| {
                seed_active_participation(tx, "w1", "alpha")?;
                seed_active_participation(tx, "w1", "beta")?;
                seed_active_participation(tx, "w2", "gamma")?;

                let op_render = store::write(
                    tx,
                    "operator_render",
                    "render-1",
                    0,
                    &json!({"operator": "admin", "tool": "geometry.render"}),
                    None,
                )?;
                let run_finish = store::write(
                    tx,
                    "run_finish",
                    "sess-1",
                    0,
                    &json!({"session": "sess-1", "requested_by": "admin"}),
                    None,
                )?;
                let ctrl_global = store::write(
                    tx,
                    "control",
                    "global",
                    0,
                    &json!({"scope": "global", "state": "running", "revision": 1, "reason": "ok", "updated": 1}),
                    None,
                )?;
                let ctrl_alpha = store::write(
                    tx,
                    "control",
                    "persona:alpha",
                    0,
                    &json!({"scope": "persona:alpha", "state": "paused", "revision": 1, "reason": "private reason", "updated": 1}),
                    None,
                )?;
                let ctrl_w1 = store::write(
                    tx,
                    "control",
                    "work:w1",
                    0,
                    &json!({"scope": "work:w1", "state": "paused", "revision": 1, "reason": "w1 pause", "updated": 1}),
                    None,
                )?;
                let wc_d = store::put(tx, &json!({"url": "https://example.com", "cached": true}))?;
                tx.execute(
                    "INSERT INTO web_cache(work, kind, cache_key, receipt_digest, actor, stored_at)
                     VALUES('w1', 'web.fetch', 'https://example.com', ?1, 'alpha', 100)",
                    params![wc_d],
                )?;

                Ok((op_render, run_finish, ctrl_global, ctrl_alpha, ctrl_w1, wc_d))
            })
            .expect("seed operator and control records");

        for (ver_ref, label) in [
            (&op_render_ref, "operator_render"),
            (&run_finish_ref, "run_finish"),
        ] {
            let handle = ver_ref.handle();
            let obj_ref = format!("object:{}", ver_ref.digest);
            let rec = store::exact(&st.db, &handle).expect("exact");
            for actor in ["alpha", "beta", "gamma"] {
                assert!(lookup(&st.db, Some(actor), &handle).is_err(), "{label} lookup {actor}");
                assert!(record(&st.db, Some(actor), &rec).is_err(), "{label} record {actor}");
                assert!(
                    object(&st.db, Some(actor), &ver_ref.digest, &obj_ref).is_err(),
                    "{label} object {actor}"
                );
            }
        }

        // `control:global@1` allowed for all personas.
        let global_rec = store::exact(&st.db, &ctrl_global_ref.handle()).expect("global ctrl");
        for actor in ["alpha", "beta", "gamma"] {
            assert!(record(&st.db, Some(actor), &global_rec).is_ok());
            assert!(object(
                &st.db,
                Some(actor),
                &ctrl_global_ref.digest,
                &format!("object:{}", ctrl_global_ref.digest)
            )
            .is_ok());
        }

        // `control:persona:alpha@1` allowed only for `alpha`, denied to `beta`.
        let alpha_rec = store::exact(&st.db, &ctrl_alpha_ref.handle()).expect("alpha ctrl");
        assert!(record(&st.db, Some("alpha"), &alpha_rec).is_ok());
        assert!(record(&st.db, Some("beta"), &alpha_rec).is_err());
        assert!(object(
            &st.db,
            Some("beta"),
            &ctrl_alpha_ref.digest,
            &format!("object:{}", ctrl_alpha_ref.digest)
        )
        .is_err());

        // `control:work:w1@1` allowed for `w1` participants (`alpha`, `beta`), denied to `gamma` (`w2`).
        let w1_rec = store::exact(&st.db, &ctrl_w1_ref.handle()).expect("w1 ctrl");
        assert!(record(&st.db, Some("alpha"), &w1_rec).is_ok());
        assert!(record(&st.db, Some("beta"), &w1_rec).is_ok());
        assert!(record(&st.db, Some("gamma"), &w1_rec).is_err());
        assert!(object(
            &st.db,
            Some("gamma"),
            &ctrl_w1_ref.digest,
            &format!("object:{}", ctrl_w1_ref.digest)
        )
        .is_err());

        // `web_cache.receipt_digest` allowed for `w1` participants, denied cross-work to `gamma`.
        let wc_ref = format!("object:{wc_d}");
        assert!(object(&st.db, Some("alpha"), &wc_d, &wc_ref).is_ok());
        assert!(object(&st.db, Some("beta"), &wc_d, &wc_ref).is_ok());
        assert!(object(&st.db, Some("gamma"), &wc_d, &wc_ref).is_err());
    }

    #[test]
    fn homeostasis_friction_and_proposal_are_denied_to_personas() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut st = store::Store::create(tmp.path(), |_| Ok(())).expect("create store");

        let (fric_ver, prop_ver, fric_ev_d, prop_ev_d) = st
            .transaction(|tx| {
                seed_active_participation(tx, "w1", "alpha")?;
                let fric_ver = store::write(
                    tx,
                    "homeostasis.friction",
                    "fric-1",
                    0,
                    &json!({"kind": "workcell_failure", "surface": "codex"}),
                    None,
                )?;
                let prop_ver = store::write(
                    tx,
                    "homeostasis.proposal",
                    "prop-1",
                    0,
                    &json!({"title": "Internal self-healing proposal"}),
                    None,
                )?;
                let fric_ev_body = json!({"kind": "transport_error", "summary": "internal friction"});
                let prop_ev_body = json!({"proposal_id": "p-1", "summary": "internal proposal"});
                let fric_ev_d = store::put(tx, &fric_ev_body)?;
                let prop_ev_d = store::put(tx, &prop_ev_body)?;
                tx.execute(
                    "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                     VALUES('w1', 'runtime', 'alpha', 'homeostasis.friction', ?1, NULL, 100)",
                    params![fric_ev_d],
                )?;
                tx.execute(
                    "INSERT INTO events(work, actor, target, kind, digest, invocation, created)
                     VALUES('w1', 'runtime', 'alpha', 'homeostasis.proposal', ?1, NULL, 101)",
                    params![prop_ev_d],
                )?;
                Ok((fric_ver, prop_ver, fric_ev_d, prop_ev_d))
            })
            .expect("seed homeostasis records and events");

        for (ver_ref, ev_d, label) in [
            (&fric_ver, &fric_ev_d, "homeostasis.friction"),
            (&prop_ver, &prop_ev_d, "homeostasis.proposal"),
        ] {
            let handle = ver_ref.handle();
            let rec = store::exact(&st.db, &handle).expect("exact");
            assert!(lookup(&st.db, Some("alpha"), &handle).is_err(), "{label} lookup denied");
            assert!(record(&st.db, Some("alpha"), &rec).is_err(), "{label} record denied");
            assert!(
                object(&st.db, Some("alpha"), &ver_ref.digest, &format!("object:{}", ver_ref.digest))
                    .is_err(),
                "{label} version object denied"
            );
            assert!(
                object(&st.db, Some("alpha"), ev_d, &format!("object:{ev_d}")).is_err(),
                "{label} event object denied"
            );
            assert!(
                object(&st.db, None, ev_d, &format!("object:{ev_d}")).is_ok(),
                "{label} runtime read allowed"
            );
        }
    }

    #[test]
    fn dissolved_activity_authorizes_prior_accepted_actor_even_when_accepted_flag_cleared() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut st = store::Store::create(tmp.path(), |_| Ok(())).expect("create store");

        let work_obj_d = st
            .transaction(|tx| {
                // `alpha` invited + accepted before dissolution; `part.accepted` then cleared on dissolution.
                store::event(tx, "w_diss", "user", "alpha", "invitation", &json!({}), None)?;
                store::event(
                    tx,
                    "w_diss",
                    "alpha",
                    "*",
                    "invitation_response",
                    &json!({"accept": true}),
                    None,
                )?;
                // `beta` invited only, never accepted before dissolution.
                store::event(tx, "w_diss", "user", "beta", "invitation", &json!({}), None)?;
                // `gamma` accepted, then left before dissolution.
                store::event(tx, "w_diss", "user", "gamma", "invitation", &json!({}), None)?;
                store::event(
                    tx,
                    "w_diss",
                    "gamma",
                    "*",
                    "invitation_response",
                    &json!({"accept": true}),
                    None,
                )?;
                store::event(
                    tx,
                    "w_diss",
                    "gamma",
                    "*",
                    "participation_left",
                    &json!({"reason": "leaving early"}),
                    None,
                )?;

                let work_obj_d = store::put(tx, &json!({"url": "https://example.org", "captured": true}))?;
                tx.execute(
                    "INSERT INTO web_cache(work, kind, cache_key, receipt_digest, actor, stored_at)
                     VALUES('w_diss', 'web.fetch', 'https://example.org', ?1, 'alpha', 100)",
                    params![work_obj_d],
                )?;

                // Dissolve activity and clear `accepted` flags on participation heads.
                store::event(
                    tx,
                    "w_diss",
                    "user",
                    "*",
                    "activity_dissolved",
                    &json!({"reason": "done"}),
                    None,
                )?;
                for (actor, departure) in [
                    ("alpha", Value::Null),
                    ("beta", Value::Null),
                    ("gamma", json!("departure:g@1")),
                ] {
                    store::write(
                        tx,
                        "participation",
                        &format!("w_diss/{actor}"),
                        0,
                        &json!({
                            "persona": actor,
                            "work": "w_diss",
                            "accepted": false,
                            "declined": false,
                            "departure": departure,
                            "closed_by_activity": "experience:event-dissolved@1",
                        }),
                        None,
                    )?;
                }
                Ok(work_obj_d)
            })
            .expect("seed dissolved activity");

        let obj_ref = format!("object:{work_obj_d}");
        assert!(
            object(&st.db, Some("alpha"), &work_obj_d, &obj_ref).is_ok(),
            "alpha accepted prior to dissolution and should retain read scope"
        );
        assert!(
            object(&st.db, Some("beta"), &work_obj_d, &obj_ref).is_err(),
            "beta never accepted before dissolution and must be denied"
        );
        assert!(
            object(&st.db, Some("gamma"), &work_obj_d, &obj_ref).is_err(),
            "gamma departed prior to dissolution and must be denied"
        );
    }
}
