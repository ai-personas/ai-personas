//! A finding belongs to the constituent versions and brief the reviewer assessed.
//! Matching those identities does not establish the truth of the finding.
pub mod after_issue;
mod notice;
pub use notice::FindingNotice;
mod comparisons;
mod files;
pub use files::EvidenceFile;
pub use comparisons::lookup;
pub(super) use comparisons::{edition_notes, lookup_for};
pub(super) mod peer;
mod publication;
use super::{context, failure, id, operations, store, tray, Result};
use clap::{Args, ValueEnum};
use rusqlite::{params, Connection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, Args, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    /// Review an issued delivery and the exact brief under which it was submitted.
    #[arg(long)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// Or select exact assets as a proposed package under the reporting activity's current brief.
    #[arg(long = "artifact")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// Extra exact inputs governing a proposed package, such as a material specification. An issued delivery supplies its own declared inputs.
    #[arg(long = "input")]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
}

impl<'de> serde::Deserialize<'de> for Subject {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SubjectObject {
            #[serde(default)]
            delivery: Option<String>,
            #[serde(default)]
            artifacts: Vec<String>,
            #[serde(default)]
            inputs: Vec<String>,
        }

        struct SubjectVisitor;

        impl<'de> serde::de::Visitor<'de> for SubjectVisitor {
            type Value = Subject;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(
                    "a subject object {\"delivery\":\"delivery:<id>@<rev>\"} or {\"artifacts\":[\"asset:<id>@<rev>\"]}, a shorthand delivery:/asset: handle string, or an array of asset: handles",
                )
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                let trimmed = value.trim();
                if trimmed.starts_with("delivery:") {
                    Ok(Subject {
                        delivery: Some(trimmed.to_owned()),
                        artifacts: Vec::new(),
                        inputs: Vec::new(),
                    })
                } else if trimmed.starts_with("asset:") {
                    Ok(Subject {
                        delivery: None,
                        artifacts: vec![trimmed.to_owned()],
                        inputs: Vec::new(),
                    })
                } else if trimmed.starts_with('$') {
                    Err(E::custom(
                        "ambiguous alias in string subject; pass {\"delivery\":\"$id\"} or {\"artifacts\":[\"$id\"]}",
                    ))
                } else {
                    Err(E::custom(
                        "expected {\"delivery\":\"delivery:<id>@<rev>\"} or {\"artifacts\":[\"asset:<id>@<rev>\"]}",
                    ))
                }
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut artifacts = Vec::new();
                while let Some(item) = seq.next_element::<String>()? {
                    let trimmed = item.trim();
                    if trimmed.starts_with("asset:") {
                        artifacts.push(trimmed.to_owned());
                    } else if trimmed.starts_with('$') {
                        return Err(serde::de::Error::custom(
                            "ambiguous alias in array subject; pass {\"artifacts\":[\"$id\"]}",
                        ));
                    } else {
                        return Err(serde::de::Error::custom(
                            "expected array of \"asset:<id>@<rev>\" handles or an object {\"delivery\":\"delivery:<id>@<rev>\"} / {\"artifacts\":[\"asset:<id>@<rev>\"]}",
                        ));
                    }
                }
                Ok(Subject {
                    delivery: None,
                    artifacts,
                    inputs: Vec::new(),
                })
            }

            fn visit_map<A>(self, map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let obj = SubjectObject::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                Ok(Subject {
                    delivery: obj.delivery,
                    artifacts: obj.artifacts,
                    inputs: obj.inputs,
                })
            }
        }

        deserializer.deserialize_any(SubjectVisitor)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Supported,
    Concern,
    Inconclusive,
}

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Review {
    #[command(flatten)]
    pub subject: Subject,
    /// Exact brief the reviewer saw. Publishing fails if this package now resolves to another brief.
    #[arg(long)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_mandate: Option<String>,
    /// The particular claim, interface or intended use you assessed.
    #[arg(long)]
    pub criterion: String,
    /// Your assessment on that criterion, including key observations and any relevant notes.
    #[arg(long)]
    pub finding: String,
    #[arg(long)]
    pub verdict: Verdict,
    /// Optional exact retained references associated with this review (such as files, receipts, or experiences).
    #[arg(long = "evidence")]
    #[serde(default)]
    pub evidence: Vec<String>,
}

#[derive(Clone, Debug, Args, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    #[command(flatten)]
    pub subject: Subject,
    /// Optionally compare one exact package_review, even if it shares no files with this package.
    #[arg(long)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<String>,
    #[arg(long, default_value_t = 0)]
    #[serde(default)]
    pub offset: usize,
    #[arg(long,default_value_t=page_size())]
    #[serde(default = "page_size")]
    pub page_size: usize,
}
fn page_size() -> usize {
    20
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
struct Member {
    reference: String,
    content: String,
    content_author: Option<String>,
}
type Members = BTreeMap<String, Member>;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Package {
    delivery: Option<String>,
    title: Option<String>,
    mandate: Option<String>,
    members: Members,
    #[serde(default)]
    inputs: BTreeSet<String>,
}

impl Package {
    fn same_basis(&self, other: &Self) -> bool {
        self.mandate.is_some()
            && self.mandate == other.mandate
            && self.members == other.members
            && self.inputs == other.inputs
    }
}

struct Target {
    package: Package,
    delivery_owner: Option<String>,
    release_order: Option<i64>,
    cited: BTreeSet<String>,
    relied_on: BTreeSet<String>,
}

fn typed(db: &Connection, reference: &str, kind: &str) -> Result<store::Record> {
    let record = store::exact(db, reference)?;
    if record.reference.kind != kind || record.reference.handle() != reference {
        return Err(failure(format!("Choose an exact {kind} reference")));
    }
    if kind == "package_review" && record.body["reference"] != reference {
        return Err(failure("Review identity differs from its retained version"));
    }
    Ok(record)
}

pub(super) fn check_reference(db: &Connection, reference: &str) -> Result<()> {
    typed(db, reference, "package_review").map(|_| ())
}

/// Used on open and save, including Studio's raw record viewer. An index row
/// or a once-verified comparison page is not sufficient to attribute the words.
pub fn published_record(db: &Connection, reference: &str) -> Result<store::Record> {
    let record = typed(db, reference, "package_review")?;
    publication::checked(db, &record, None)?;
    Ok(record)
}

/// An exact address can be selected before its publishing decision commits.
/// Leave a missing proof readable as a gap, without quoting the record or
/// preventing a later healthy decision from inspecting it afresh.
pub(super) fn read_finding(db: &Connection, reference: &str, record: &store::Record) -> Result<Value> {
    if record.reference.handle() != reference { return Err(failure("Choose a canonical exact review revision")); }
    Ok(match publication::checked(db, record, None) {
        Ok(proof) => json!({"reference":reference,"record":record.body,"publication_event":proof.sequence}),
        Err(e) => json!({"reference":reference,"unavailable":format!("Cannot verify review publication: {e}")}),
    })
}

fn members(db: &Connection, artifacts: &[String]) -> Result<Members> {
    if artifacts.is_empty() {
        return Err(failure(
            "Choose at least one exact asset for a package review",
        ));
    }
    operations::package_paths(db, artifacts)?
        .into_iter()
        .map(|(path, reference)| {
            let asset = typed(db, &reference, "asset")?;
            let digest = asset.body["blob"]
                .as_str()
                .ok_or_else(|| failure("Package asset is missing its content reference"))?;
            let author = asset.body["last_content_author"]
                .as_str()
                .map(str::to_owned);
            Ok((
                path.to_string_lossy().into_owned(),
                Member {
                    reference,
                    content: format!("object:{digest}"),
                    content_author: author,
                },
            ))
        })
        .collect()
}
fn refs(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}
fn version_order(db: &Connection, r: &store::Reference) -> Result<i64> {
    let mut stmt = db.prepare_cached(
        "SELECT rowid FROM versions WHERE kind=?1 AND id=?2 AND revision=?3",
    )?;
    Ok(stmt.query_row(params![r.kind, r.id, r.revision], |row| row.get(0))?)
}

fn target(
    db: &Connection,
    subject: &Subject,
    work: Option<&str>,
    reader: Option<&str>,
) -> Result<Target> {
    if let Some(reference) = &subject.delivery {
        if !subject.artifacts.is_empty() || !subject.inputs.is_empty() {
            return Err(failure(
                "Choose one issued delivery or a proposed set of files and inputs",
            ));
        }
        let item = typed(db, reference, "delivery")?;
        let artifacts: Vec<String> = serde_json::from_value(item.body["artifacts"].clone())?;
        let work = item.body["work"]
            .as_str()
            .ok_or_else(|| failure("Delivery has no recorded activity"))?;
        let mandate = match item.body["mandate"].as_str() {
            Some(m) => Some(m.to_owned()),
            None => store::delivery_mandates(db, Some(work))?
                .get(reference)
                .and_then(|r| r["delivered_under"].as_str())
                .map(str::to_owned),
        };
        let delivery_owner = item.body["owner"].as_str().map(str::to_owned);
        Ok(Target {
            package: Package {
                delivery: Some(reference.clone()),
                title: item.body["title"].as_str().map(str::to_owned),
                mandate,
                members: members(db, &artifacts)?,
                inputs: refs(&item.body["review_inputs"]),
            },
            delivery_owner,
            release_order: Some(version_order(db, &item.reference)?),
            cited: refs(&item.body["evidence"]),
            relied_on: refs(&item.body["reviews"]),
        })
    } else {
        operations::check_shared_evidence(db, reader, &subject.inputs)?;
        let mandate = work
            .map(|w| store::required(db, "work", w).map(|r| r.reference.handle()))
            .transpose()?;
        Ok(Target {
            package: Package {
                delivery: None,
                title: None,
                mandate,
                members: members(db, &subject.artifacts)?,
                inputs: subject.inputs.iter().cloned().collect(),
            },
            delivery_owner: None,
            release_order: None,
            cited: BTreeSet::new(),
            relied_on: BTreeSet::new(),
        })
    }
}

pub(super) enum Publisher<'a> {
    Persona(&'a str),
    Operator(&'a crate::neural::input_files::InputFiles),
}

type ObservedArtifactReads = (BTreeMap<String, Vec<Value>>, Vec<String>);

fn collect_observed_artifact_reads(
    db: &Connection,
    work: &str,
    actor: &str,
    call: &str,
    members: &Members,
) -> Result<ObservedArtifactReads> {
    let mut inspected: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut record_hit = |reference: &str, entry: Value| {
        let list = inspected.entry(reference.to_owned()).or_default();
        if !list.contains(&entry) {
            list.push(entry);
        }
    };

    // 1. Direct authorship of the exact content bytes in this work counts (excluding
    //    asset.import and asset.register, which retain host/tool bytes without supplying
    //    their contents to the actor).
    for member in members.values() {
        let asset = typed(db, &member.reference, "asset")?;
        if member.content_author.as_deref() == Some(actor)
            && asset.body["work"].as_str() == Some(work)
            && !operations::is_imported_or_registered_asset(db, &asset.body)?
        {
            record_hit(
                &member.reference,
                json!({
                    "via": "authored_in_work",
                    "content": member.content,
                }),
            );
        }
    }

    // 2. Scan this actor's accepted snapshots in this work plus the current decision's
    //    snapshot for genuine byte observations (never unopened handles, metadata-only
    //    leads, context_recovery manifests, or auto-truncated previews).
    let snap_digests: Vec<String> = {
        let mut stmt = db.prepare_cached(
            "SELECT rowid, snapshot FROM invocations
             WHERE work=?1 AND actor=?2 AND state='accepted'
             UNION
             SELECT rowid, snapshot FROM invocations
             WHERE id=?3 AND work=?1 AND actor=?2
             ORDER BY 1",
        )?;
        let collected = stmt
            .query_map(params![work, actor, call], |r| r.get::<_, String>(1))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };

    for digest in snap_digests {
        // Read raw snapshot root bytes directly without rehydrating `data_refs`:
        // only inline `model`, `tray_4_receipt.context_recovery`,
        // `tray_3_chosen_pages.selected_resources`, and `tray_2_commission.new_events`
        // are inspected here.
        let raw = store::bytes_arc(db, &digest)?;
        let snap: Value = serde_json::from_slice(&raw)?;
        if snap["model"].is_null() {
            continue;
        }
        let data = &snap["data"];
        if tray::has_context_recovery(data) {
            continue;
        }

        for source in context::supplied_resources(data) {
            let val = source.value;
            let is_lead_only = val["lead_only_not_full_read"] == true
                || val["truncated"] == true
                || val["body_complete"] == false
                || val["body_not_supplied"] == true;
            if is_lead_only {
                continue;
            }
            if val["binary"] == true && !val["image_blob"].is_string() {
                continue;
            }
            let Some(body) = context::read_observations::ReadBody::from_result(val) else {
                continue;
            };
            let (kind, range, total) = match body {
                context::read_observations::ReadBody::Bytes {
                    view: context::read_observations::ByteView::Text,
                    range,
                    total,
                } => ("text", range, total),
                context::read_observations::ReadBody::Bytes {
                    view: context::read_observations::ByteView::Image,
                    range,
                    total,
                } => ("image", range, total),
                _ => continue,
            };
            if total > 0 && range.start >= range.end {
                continue;
            }
            let src_ref = val["reference"].as_str();
            let meta_blob = val["metadata"]["blob"]
                .as_str()
                .map(|b| format!("object:{b}"));
            let img_blob = val["image_blob"]
                .as_str()
                .map(|b| format!("object:{b}"));
            for member in members.values() {
                let ref_matches = src_ref == Some(member.reference.as_str())
                    && meta_blob
                        .as_deref()
                        .is_none_or(|b| b == member.content.as_str());
                let content_matches = src_ref == Some(member.content.as_str())
                    || meta_blob.as_deref() == Some(member.content.as_str())
                    || img_blob.as_deref() == Some(member.content.as_str());
                if ref_matches || content_matches {
                    record_hit(
                        &member.reference,
                        json!({
                            "via": source.via,
                            "kind": kind,
                            "range": [range.start, range.end],
                            "bytes": total,
                        }),
                    );
                }
            }
        }

        // Specialized binary inspection receipts (ZIP member text, rendered PDF pages,
        // rendered SVG previews, STL mesh inspections/profiles) plus workspace write/edit,
        // asset save, command stream, image/geometry render, and delegated workcell artifacts,
        // aligned with `operations::scan_snapshot_observations`.
        for event in tray::new_events(data) {
            if event["omitted"] == true {
                continue;
            }
            if event["kind"] == "tool_result"
                && event["actor"] == actor
                && event["target"] == actor
            {
                let Some(tool) = event["body"]["tool"].as_str() else {
                    continue;
                };
                let res = &event["supplied_result"];
                if !res.is_object() {
                    continue;
                }
                match tool {
                    "asset.read_zip_text" if res["text_supplied"] == true => {
                        let archive_ref = res["archive"]["reference"].as_str();
                        let archive_blob = res["archive"]["sha256"]
                            .as_str()
                            .map(|s| format!("object:{s}"));
                        for member in members.values() {
                            if archive_ref == Some(member.reference.as_str())
                                || archive_blob.as_deref() == Some(member.content.as_str())
                            {
                                record_hit(
                                    &member.reference,
                                    json!({
                                        "via": tool,
                                        "member": res["member"],
                                        "range": res["member_range"],
                                        "bytes": res["member_bytes"],
                                    }),
                                );
                            }
                        }
                    }
                    "document.render_pdf"
                        if res["success"] == true && res["image_blob"].is_string() =>
                    {
                        let src = res["source"].as_str();
                        let src_bytes = res["source_bytes"].as_str();
                        for member in members.values() {
                            if src == Some(member.reference.as_str())
                                || src_bytes == Some(member.content.as_str())
                            {
                                record_hit(
                                    &member.reference,
                                    json!({
                                        "via": tool,
                                        "page": res["page"],
                                        "page_count": res["page_count"],
                                        "bytes": res["source_byte_count"],
                                    }),
                                );
                            }
                        }
                    }
                    "image.render_svg" if res["image_blob"].is_string() => {
                        let src = res["source"].as_str();
                        let src_bytes = res["source_bytes"].as_str();
                        for member in members.values() {
                            if src == Some(member.reference.as_str())
                                || src_bytes == Some(member.content.as_str())
                            {
                                record_hit(
                                    &member.reference,
                                    json!({
                                        "via": tool,
                                        "width": res["width"],
                                        "height": res["height"],
                                    }),
                                );
                            }
                        }
                    }
                    "geometry.inspect_stl" | "geometry.profile_stl"
                        if res["error"].is_null() && res["mesh"].is_string() =>
                    {
                        let src = res["reference"].as_str();
                        let mesh = res["mesh"].as_str();
                        for member in members.values() {
                            if src == Some(member.reference.as_str())
                                || mesh == Some(member.content.as_str())
                            {
                                record_hit(
                                    &member.reference,
                                    json!({
                                        "via": tool,
                                        "mesh": res["mesh"],
                                        "bytes": res["bytes"],
                                    }),
                                );
                            }
                        }
                    }
                    "workspace.write" | "workspace.edit" => {
                        if let Some(obj_ref) = res["object"]
                            .as_str()
                            .or_else(|| res["reference"].as_str())
                        {
                            for member in members.values() {
                                if obj_ref == member.reference || obj_ref == member.content {
                                    record_hit(
                                        &member.reference,
                                        json!({
                                            "via": tool,
                                            "content": obj_ref,
                                        }),
                                    );
                                }
                            }
                        }
                    }
                    "asset.save" => {
                        let saved_ref = res["reference"].as_str();
                        let saved_blob = res["blob"].as_str().map(|b| format!("object:{b}"));
                        for member in members.values() {
                            if saved_ref == Some(member.reference.as_str())
                                || saved_blob.as_deref() == Some(member.content.as_str())
                            {
                                record_hit(
                                    &member.reference,
                                    json!({
                                        "via": tool,
                                        "content": member.content,
                                    }),
                                );
                            }
                        }
                    }
                    "image.read" | "geometry.render" => {
                        let img_ref = res["reference"].as_str();
                        let img_blob = res["image_blob"].as_str().map(|b| format!("object:{b}"));
                        for member in members.values() {
                            if img_ref == Some(member.reference.as_str())
                                || img_ref == Some(member.content.as_str())
                                || img_blob.as_deref() == Some(member.content.as_str())
                            {
                                record_hit(
                                    &member.reference,
                                    json!({
                                        "via": tool,
                                        "content": member.content,
                                    }),
                                );
                            }
                        }
                    }
                    "command.local" | "command.run" => {
                        for stream in [
                            &res["result"]["stdout"],
                            &res["result"]["stderr"],
                            &res["stdout"],
                            &res["stderr"],
                        ] {
                            if !stream.is_object() {
                                continue;
                            }
                            let s_lead_only = stream["lead_only_not_full_read"] == true
                                || stream["truncated"] == true
                                || stream["body_complete"] == false
                                || stream["excerpt_complete"] == false;
                            if s_lead_only
                                || !(stream["text"].is_string()
                                    || stream["excerpt"].is_string()
                                    || stream["body_complete"] == true)
                            {
                                continue;
                            }
                            if let Some(s_ref) = stream["object"]
                                .as_str()
                                .or_else(|| stream["reference"].as_str())
                            {
                                for member in members.values() {
                                    if s_ref == member.content || s_ref == member.reference {
                                        record_hit(
                                            &member.reference,
                                            json!({
                                                "via": tool,
                                                "content": s_ref,
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            } else if matches!(
                event["kind"].as_str(),
                Some("delegated_task_completed" | "delegated_consultation")
            ) && event["body"].is_object()
            {
                if let Some(arts) = event["body"]["artifacts"].as_array() {
                    for art in arts {
                        for key in ["content_reference", "reference"] {
                            if let Some(r) = art
                                .get(key)
                                .and_then(Value::as_str)
                                .filter(|s| s.starts_with("object:") || s.starts_with("asset:"))
                            {
                                for member in members.values() {
                                    if r == member.reference || r == member.content {
                                        record_hit(
                                            &member.reference,
                                            json!({
                                                "via": event["kind"],
                                                "content": r,
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let unread: Vec<String> = members
        .iter()
        .filter(|(_, m)| !inspected.contains_key(&m.reference))
        .map(|(path, m)| format!("{} ({})", m.reference, path))
        .collect();
    Ok((inspected, unread))
}

pub(super) fn publish(
    db: &Connection,
    work: &str,
    author: &str,
    publisher: Publisher<'_>,
    input: &Review,
) -> Result<Value> {
    let call = match publisher {
        Publisher::Persona(call) => Some(call),
        Publisher::Operator(_) => {
            if let Some(r) = &input.subject.delivery { after_issue::public_issue(db, r)?; }
            None
        }
    };
    if input.criterion.trim().is_empty() || input.finding.trim().is_empty() {
        return Err(failure(
            "Give the criterion you assessed and what you found",
        ));
    }
    let live_secrets = crate::secret_hygiene::collect_live_secrets_for_db(db, &[]);
    let mut scan = crate::secret_hygiene::ScanReport::default();
    operations::scan_text_hygiene(
        "package_review.criterion",
        &input.criterion,
        &live_secrets,
        &mut scan,
    );
    operations::scan_text_hygiene(
        "package_review.finding",
        &input.finding,
        &live_secrets,
        &mut scan,
    );
    if let Publisher::Operator(files) = &publisher {
        for (i, file) in files.captured().iter().enumerate() {
            operations::scan_text_hygiene(
                &format!("package_review.attachments[{i}].name"),
                file.name(),
                &live_secrets,
                &mut scan,
            );
            operations::scan_bytes_hygiene(
                &format!("package_review.attachments[{i}]({})", file.name()),
                file.content(),
                &live_secrets,
                &mut scan,
            );
        }
    }
    if !scan.is_clean() {
        return Err(failure(scan.format_block_error(
            "package_review",
            "Remove secrets or credentials from package review criterion, finding, and attachments before publishing.",
        )));
    }
    let reporting = store::required(db, "work", work)?;
    let resolved_target = target(db, &input.subject, Some(work), call.map(|_| author))?;
    let delivery_owner = resolved_target.delivery_owner;
    let subject = resolved_target.package;
    let reviewer_independent = !(call.is_some()
        && (delivery_owner.as_deref() == Some(author)
            || subject
                .members
                .values()
                .any(|m| m.content_author.as_deref() == Some(author))));
    if let Some(expected) = &input.expected_mandate {
        if subject.mandate.as_ref() != Some(expected) {
            if !(expected.starts_with("work:") && expected.contains('@')) {
                return Err(failure(format!(
                    "expected_mandate must be an exact work:<id>@<rev> handle (or omitted/null), not {expected:?}. Omit expected_mandate or pass the exact work:<id>@<rev> handle."
                )));
            }
            return Err(failure(
                "The reviewed brief changed. Reload the package before publishing your finding.",
            ));
        }
    }
    let read_verification = if let Some(call) = call {
        let (inspected_ranges, unread) =
            collect_observed_artifact_reads(db, work, author, call, &subject.members)?;
        if input.verdict == Verdict::Supported && !unread.is_empty() {
            return Err(failure(format!(
                "Cannot issue verdict \"supported\" before reading the actual artifact bytes (unopened handles and truncated lead previews are not read pages). Read the artifact bytes via asset.read in an earlier turn (same-turn asset.read outputs arrive on the next turn) before issuing \"supported\" for: {}",
                unread.join(", ")
            )));
        }
        Some((inspected_ranges, unread.is_empty()))
    } else {
        None
    };
    operations::check_shared_evidence(db, call.map(|_| author), &input.evidence)?;
    let key = id("review")?;
    let reference = format!("package_review:{key}@1");
    let mut body = json!({"reference":reference,"subject":subject,"author":author,"author_kind":if call.is_some(){"persona"}else{"operator"},
        "reviewer_independent":reviewer_independent,
        "work":work,"reporting_mandate":reporting.reference.handle(),"decision":call,"criterion":input.criterion,
        "finding":input.finding,"verdict":input.verdict,"evidence":input.evidence});
    if let Publisher::Operator(files) = publisher {
        if !files.is_empty() {
            body["attachments"] = json!(files.retain(db)?);
            files::manifest(&body)?;
        }
    }
    let written = store::write(db, "package_review", &key, 0, &body, call)?;
    let sender = if call.is_some() {
        author.to_owned()
    } else {
        format!("operator:{author}")
    };
    let mut notice = super::protocol::PublicationKind::PackageReview.notice(&reference, &body);
    // Operators have no retained model choice against which to check the
    // full finding. Commit its exact text and evidence to the broadcast.
    if call.is_none() { notice["published_record"] = json!(format!("object:{}", written.digest)); }
    store::event(db, work, &sender, "*", "package_review", &notice, call)?;
    let mut result = json!({"reference":reference,"verdict":input.verdict,"reviewer_independent":reviewer_independent,"reviewed_delivery":subject.delivery,"reviewed_mandate":subject.mandate});
    if !reviewer_independent {
        result["note"] = json!("Self-review recorded; independent peer review still requires a different persona.");
    }
    if let Some((inspected_ranges, all_read)) = read_verification {
        result["read_verified"] = json!(all_read);
        result["inspected_ranges"] = json!(inspected_ranges);
    }
    if let (Some(call), Some(delivery)) = (call, subject.delivery.as_deref()) {
        if let Some(address) = peer::notify_issuer(db, work, author, call, delivery, &notice)? {
            result["issuer_notice"] = json!(address);
        }
    }
    Ok(result)
}

fn asset_id(reference: &str) -> &str {
    reference.rsplit_once('@').map_or(reference, |(key, _)| key)
}

fn related(before: &Members, after: &Members) -> bool {
    let ids: BTreeSet<_> = before.values().map(|m| asset_id(&m.reference)).collect();
    after
        .iter()
        .any(|(path, m)| before.contains_key(path) || ids.contains(asset_id(&m.reference)))
}

fn compare(target: &Target, before: &Package, review: &Value, order: i64) -> Value {
    let after = &target.package;
    let paths: BTreeSet<_> = before.members.keys().chain(after.members.keys()).collect();
    let mut files = Vec::new();
    for path in paths {
        let was = before.members.get(path);
        let now = after.members.get(path);
        let change = match (was, now) {
            (Some(a), Some(b)) if a.reference == b.reference => "same",
            (Some(_), Some(_)) => "changed",
            (None, Some(_)) => "added",
            _ => "removed",
        };
        files.push(
            json!({"path":path,"change":change,"reviewed":was,"selected":now,
            "same_content":was.zip(now).map(|(a,b)|a.content==b.content)}),
        );
    }
    let same_files = before.members == after.members;
    let same_mandate = before
        .mandate
        .as_ref()
        .zip(after.mandate.as_ref())
        .map(|(a, b)| a == b);
    let reference = review["reference"].as_str().unwrap_or("");
    json!({"review":review,"files":files,"same_files":same_files,"same_mandate":same_mandate,
        "same_inputs":before.inputs==after.inputs, "same_basis":before.same_basis(after),
        "available_at_delivery":target.release_order.map(|released|order<released),
        "cited_as_evidence":target.cited.contains(reference),"listed_in_reviews":target.relied_on.contains(reference)})
}

pub(super) fn check_reliance(
    db: &Connection,
    artifacts: &[String],
    mandate: &str,
    inputs: &[String],
    reviews: &[String],
    issuing_call: &str,
) -> Result<()> {
    let selected = members(db, artifacts)?;
    let inputs: BTreeSet<_> = inputs.iter().cloned().collect();
    for reference in reviews {
        let record = typed(db, reference, "package_review")?;
        // A review just written by an earlier operation in this accepting
        // transaction is committed atomically with the issue. For an existing
        // review require its publication, not just matching file identities.
        if !store::written_by(db, &record, issuing_call)? { publication::checked(db, &record, None)?; }
        let reviewed: Package = serde_json::from_value(record.body["subject"].clone())?;
        if reviewed.members != selected
            || reviewed.inputs != inputs
            || reviewed.mandate.as_deref() != Some(mandate)
        {
            return Err(failure(format!("{reference} does not match this package's exact artifacts, declared review_inputs, and current brief. Use result.reviews to inspect differences; pass reviews of earlier editions in evidence instead of reviews.")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_deserializes_object_forms_and_denies_unknown_fields() {
        let delivery: Subject =
            serde_json::from_value(json!({"delivery": "delivery:d-1@1"})).expect("delivery obj");
        assert_eq!(delivery.delivery.as_deref(), Some("delivery:d-1@1"));
        assert!(delivery.artifacts.is_empty());
        assert!(delivery.inputs.is_empty());

        let proposed: Subject = serde_json::from_value(json!({
            "artifacts": ["asset:a-1@1", "asset:a-2@2"],
            "inputs": ["asset:spec@1"]
        }))
        .expect("artifacts obj");
        assert!(proposed.delivery.is_none());
        assert_eq!(proposed.artifacts, vec!["asset:a-1@1", "asset:a-2@2"]);
        assert_eq!(proposed.inputs, vec!["asset:spec@1"]);

        let unknown = serde_json::from_value::<Subject>(json!({
            "delivery": "delivery:d-1@1",
            "extra": true
        }));
        assert!(unknown.is_err(), "unknown fields must be rejected");
    }

    #[test]
    fn subject_deserializes_string_and_array_shorthands() {
        let delivery: Subject =
            serde_json::from_value(json!("  delivery:d-1@1  ")).expect("delivery str");
        assert_eq!(delivery.delivery.as_deref(), Some("delivery:d-1@1"));
        assert!(delivery.artifacts.is_empty());
        assert!(delivery.inputs.is_empty());

        let single_asset: Subject =
            serde_json::from_value(json!("asset:a-1@3")).expect("asset str");
        assert!(single_asset.delivery.is_none());
        assert_eq!(single_asset.artifacts, vec!["asset:a-1@3"]);
        assert!(single_asset.inputs.is_empty());

        let multi_asset: Subject =
            serde_json::from_value(json!(["asset:a-1@1", " asset:a-2@2 "])).expect("asset seq");
        assert!(multi_asset.delivery.is_none());
        assert_eq!(multi_asset.artifacts, vec!["asset:a-1@1", "asset:a-2@2"]);
        assert!(multi_asset.inputs.is_empty());

        let review: Review = serde_json::from_value(json!({
            "subject": "delivery:d-1@1",
            "criterion": "accuracy",
            "finding": "looks solid",
            "verdict": "supported"
        }))
        .expect("review with string shorthand subject");
        assert_eq!(review.subject.delivery.as_deref(), Some("delivery:d-1@1"));
    }

    #[test]
    fn subject_rejects_ambiguous_aliases_and_invalid_shorthands() {
        let alias_err = serde_json::from_value::<Subject>(json!("$d1"))
            .expect_err("ambiguous alias string must fail");
        assert!(
            alias_err
                .to_string()
                .contains("ambiguous alias in string subject"),
            "unexpected error: {alias_err}"
        );

        let bad_str = serde_json::from_value::<Subject>(json!("work:w-1@1"))
            .expect_err("non-delivery/asset string must fail");
        assert!(
            bad_str.to_string().contains("delivery:<id>@<rev>"),
            "unexpected error: {bad_str}"
        );

        let bad_seq = serde_json::from_value::<Subject>(json!(["delivery:d-1@1"]))
            .expect_err("delivery inside array subject must fail");
        assert!(
            bad_seq.to_string().contains("asset:<id>@<rev>"),
            "unexpected error: {bad_seq}"
        );

        let alias_seq = serde_json::from_value::<Subject>(json!(["$a1"]))
            .expect_err("alias inside array subject must fail");
        assert!(
            alias_seq.to_string().contains("ambiguous alias"),
            "unexpected error: {alias_seq}"
        );
    }

    #[test]
    fn publish_blocks_single_user_url_userinfo_and_secret_operator_attachments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store::Store::create(dir.path(), |tx| {
            store::write(
                tx,
                "work",
                "w1",
                0,
                &json!({"id": "w1", "phase": "open", "kind": "task"}),
                None,
            )?;
            Ok(())
        })
        .expect("create store");

        let subject = Subject {
            delivery: None,
            artifacts: vec!["asset:a-1@1".to_owned()],
            inputs: Vec::new(),
        };

        // Single-username URL userinfo in criterion must be blocked via operations::scan_text_hygiene.
        let secret_criterion = Review {
            subject: subject.clone(),
            expected_mandate: None,
            criterion: "Verify https://tok_live_987654321@git.acme-corp.org/repo".to_owned(),
            finding: "Looks clean".to_owned(),
            verdict: Verdict::Concern,
            evidence: Vec::new(),
        };
        let err = publish(
            &store.db,
            "w1",
            "alice",
            Publisher::Persona("call-1"),
            &secret_criterion,
        )
        .expect_err("single-user URL userinfo in criterion must be rejected")
        .to_string();
        assert!(err.contains("package_review.criterion"), "got: {err}");

        // Single-username URL userinfo in finding must be blocked.
        let secret_finding = Review {
            subject: subject.clone(),
            expected_mandate: None,
            criterion: "Auth check".to_owned(),
            finding: "Found https://tok_live_987654321@git.acme-corp.org/token".to_owned(),
            verdict: Verdict::Concern,
            evidence: Vec::new(),
        };
        let err = publish(
            &store.db,
            "w1",
            "alice",
            Publisher::Persona("call-1"),
            &secret_finding,
        )
        .expect_err("single-user URL userinfo in finding must be rejected")
        .to_string();
        assert!(err.contains("package_review.finding"), "got: {err}");

        // Secret-bearing operator attachment must be rejected BEFORE retaining bytes into objects.
        let secret_file = crate::neural::input_files::CapturedFile::from_bytes(
            "notes.txt",
            b"endpoint=https://tok_live_987654321@git.acme-corp.org/api".to_vec(),
        );
        let secret_sha = secret_file.sha256().to_owned();
        let files = crate::neural::input_files::InputFiles::from(vec![secret_file]);
        let clean_review = Review {
            subject,
            expected_mandate: None,
            criterion: "Attachment review".to_owned(),
            finding: "See attached notes".to_owned(),
            verdict: Verdict::Concern,
            evidence: Vec::new(),
        };
        let err = publish(
            &store.db,
            "w1",
            "operator",
            Publisher::Operator(&files),
            &clean_review,
        )
        .expect_err("secret-bearing operator attachment must be rejected")
        .to_string();
        assert!(err.contains("package_review.attachments[0]"), "got: {err}");

        let retained: bool = store
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM objects WHERE digest=?1)",
                [&secret_sha],
                |r| r.get(0),
            )
            .expect("check objects table");
        assert!(
            !retained,
            "blocked attachment bytes must not be retained in objects table"
        );
    }

    #[test]
    fn collect_observed_artifact_reads_filters_lead_only_and_accepts_workspace_and_workcell_receipts()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut lead_blob = String::new();
        let mut ws_blob = String::new();
        let mut wc_blob = String::new();
        let store = store::Store::create(dir.path(), |tx| {
            lead_blob = store::put_bytes(tx, "text/plain; charset=utf-8", b"hello")?;
            ws_blob = store::put_bytes(tx, "text/plain; charset=utf-8", b"workspace written")?;
            wc_blob = store::put_bytes(tx, "text/plain; charset=utf-8", b"workcell artifact")?;
            for (id, path, blob) in [
                ("a-lead", "lead.txt", &lead_blob),
                ("a-ws", "ws.txt", &ws_blob),
                ("a-wc", "wc.txt", &wc_blob),
            ] {
                store::write(
                    tx,
                    "asset",
                    id,
                    0,
                    &json!({
                        "work": "w1",
                        "owner": "bob",
                        "last_content_author": "bob",
                        "path": path,
                        "blob": blob,
                        "cues": [],
                        "qualifications": []
                    }),
                    None,
                )?;
            }
            let snap = json!({
                "model": "object:model-1",
                "data": {
                    "tray_3_chosen_pages": {
                        "selected_resources": [
                            {
                                "reference": "asset:a-lead@1",
                                "text": "hello",
                                "range": [0, 5],
                                "bytes": 5,
                                "lead_only_not_full_read": true
                            },
                            {
                                "reference": "asset:a-lead@1",
                                "text": "hello",
                                "range": [0, 5],
                                "bytes": 5,
                                "body_complete": false
                            }
                        ]
                    },
                    "tray_2_commission": {
                        "new_events": [
                            {
                                "kind": "tool_result",
                                "actor": "alice",
                                "target": "alice",
                                "body": {"tool": "workspace.write"},
                                "supplied_result": {"object": format!("object:{ws_blob}")}
                            },
                            {
                                "kind": "delegated_task_completed",
                                "actor": "runtime",
                                "target": "alice",
                                "body": {
                                    "artifacts": [
                                        {"content_reference": format!("object:{wc_blob}")}
                                    ]
                                }
                            }
                        ]
                    },
                    "tray_4_receipt": {}
                }
            });
            let snap_d = store::put(tx, &snap)?;
            let resp_d = store::put(tx, &json!({}))?;
            let rec_d = store::put(tx, &json!({}))?;
            tx.execute(
                "INSERT INTO invocations(id,work,actor,state,snapshot,response,receipt,created,updated)
                 VALUES('call-rev-1','w1','alice','accepted',?1,?2,?3,1000,1000)",
                params![snap_d, resp_d, rec_d],
            )?;
            Ok(())
        })
        .expect("create store");

        let members: Members = BTreeMap::from([
            (
                "lead.txt".to_owned(),
                Member {
                    reference: "asset:a-lead@1".to_owned(),
                    content: format!("object:{lead_blob}"),
                    content_author: Some("bob".to_owned()),
                },
            ),
            (
                "ws.txt".to_owned(),
                Member {
                    reference: "asset:a-ws@1".to_owned(),
                    content: format!("object:{ws_blob}"),
                    content_author: Some("bob".to_owned()),
                },
            ),
            (
                "wc.txt".to_owned(),
                Member {
                    reference: "asset:a-wc@1".to_owned(),
                    content: format!("object:{wc_blob}"),
                    content_author: Some("bob".to_owned()),
                },
            ),
        ]);

        let (inspected, unread) =
            collect_observed_artifact_reads(&store.db, "w1", "alice", "call-rev-1", &members)
                .expect("collect observed reads");
        assert!(
            !inspected.contains_key("asset:a-lead@1"),
            "lead_only_not_full_read / body_complete:false must not grant read credit"
        );
        assert!(
            unread.iter().any(|u| u.starts_with("asset:a-lead@1")),
            "lead-only artifact must remain unread, got: {unread:?}"
        );
        assert!(
            inspected.contains_key("asset:a-ws@1"),
            "workspace.write receipt must grant read credit"
        );
        assert!(
            inspected.contains_key("asset:a-wc@1"),
            "delegated_task_completed artifact must grant read credit"
        );
    }
}
