//! Save a collection of issued editions, each in its own directory. The
//! collection is not a new integrated package or a review of the designs.
use super::{
    archive, commands, failure, human_requests, issued_files::Edition, package_review, store,
    Result,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Cursor, Read, Write},
    path::{Component, Path, PathBuf},
};

const MAX_NESTED_ZIP_MEMBERS: usize = 256;
const MAX_NESTED_ZIP_MEMBER_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Serialize)]
pub struct Exported {
    pub directory: PathBuf,
    pub delivery_count: usize,
    pub artifact_count: usize,
    pub manifest: &'static str,
    pub export_border: crate::secret_hygiene::ExportBorderReport,
    pub review_concerns_and_failed_checks: Vec<Value>,
}

fn scan_bytes_nested(
    location: &str,
    bytes: &[u8],
    live: &crate::secret_hygiene::LiveSecretSet,
    depth: u8,
) -> crate::secret_hygiene::ScanReport {
    let mut report = crate::secret_hygiene::scan_bytes(location, bytes, live);
    if depth == 0
        || bytes.len() < 4
        || !matches!(
            &bytes[..4],
            b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08"
        )
    {
        return report;
    }
    if let Ok(mut zip) = zip::ZipArchive::new(Cursor::new(bytes)) {
        let limit = zip.len().min(MAX_NESTED_ZIP_MEMBERS);
        for idx in 0..limit {
            let Ok(entry) = zip.by_index(idx) else {
                continue;
            };
            if entry.is_dir() || entry.size() > MAX_NESTED_ZIP_MEMBER_BYTES {
                continue;
            }
            let member_name = entry.name().to_owned();
            let mut member_bytes = Vec::new();
            let mut limited = entry.take(MAX_NESTED_ZIP_MEMBER_BYTES.saturating_add(1));
            if limited.read_to_end(&mut member_bytes).is_err()
                || member_bytes.len() as u64 > MAX_NESTED_ZIP_MEMBER_BYTES
            {
                continue;
            }
            if member_bytes.len() >= 4
                && matches!(
                    &member_bytes[..4],
                    b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08"
                )
            {
                let nested_loc = format!("{location}!{member_name}");
                report.merge(scan_bytes_nested(
                    &nested_loc,
                    &member_bytes,
                    live,
                    depth - 1,
                ));
            }
        }
    }
    report
}

/// CLI callers select an activity at command time. A desktop save dialog
/// additionally pins the handles and record digests it offered for export.
pub fn collection(
    root: &Path,
    directory: &Path,
    work: Option<&str>,
    listed: Option<&BTreeMap<String, String>>,
) -> Result<Exported> {
    collection_with_options(root, directory, work, listed, false)
}

pub fn collection_with_options(
    root: &Path,
    directory: &Path,
    work: Option<&str>,
    listed: Option<&BTreeMap<String, String>>,
    allow_secrets: bool,
) -> Result<Exported> {
    let db = store::open_inspection(root)?;
    if let Some(id) = work {
        store::required(&db, "work", id)?;
    }
    let deliveries: Vec<_> = store::list(&db, "delivery")?
        .into_iter()
        .filter(|r| work.is_none_or(|w| r.body["work"] == w))
        .collect();
    if let Some(listed) = listed {
        if listed.len() != deliveries.len()
            || deliveries
                .iter()
                .any(|d| listed.get(&d.reference.handle()) != Some(&d.reference.digest))
        {
            return Err(failure("The issued editions changed since this export was opened. Reopen Export deliveries to see the current selection. Nothing was saved."));
        }
    }
    if deliveries.is_empty() {
        return Err(failure(
            "No issued deliveries in this selection. Nothing was exported.",
        ));
    }
    let live_secrets = crate::secret_hygiene::collect_live_secrets_for_db(&db, &[]);
    let mut scan = crate::secret_hygiene::ScanReport::default();
    let mut included = Vec::new();
    let parent = archive::parent(directory);
    let stage = tempfile::Builder::new()
        .prefix(".personas-export-")
        .tempdir_in(parent)?;
    let mut manifest = Vec::new();
    let mut reviews = BTreeMap::new();
    let mut later_editions = BTreeMap::new();
    let mut receiving_checks_cache: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    let mut receiving_checks_by_delivery: BTreeMap<String, Value> = BTreeMap::new();
    let mut review_concerns_and_failed_checks: Vec<Value> = Vec::new();
    for head in &deliveries {
        let reference = head.reference.handle();
        let edition = Edition::open(&db, &reference)?;
        if head.reference != edition.verified.issue.record.reference {
            return Err(failure(format!(
                "The listed delivery differs from its exact issued edition: {reference}"
            )));
        }
        let folder_name = reference.replace([':', '@'], "_");
        if folder_name.is_empty() || folder_name.contains(['/', '\\', '\0']) {
            return Err(failure(format!(
                "Invalid export folder name derived from delivery reference: {reference}"
            )));
        }
        let folder = PathBuf::from(&folder_name);
        let mut comps = folder.components();
        if !matches!(comps.next(), Some(Component::Normal(_))) || comps.next().is_some() {
            return Err(failure(format!(
                "Invalid export folder name derived from delivery reference: {reference}"
            )));
        }
        // Use the same validated portable member tree as a single-package
        // export. Read and verify one file at a time, even across many issues.
        for (name, member) in human_requests::files(&db, edition.members())? {
            let relative = folder.join(name);
            let relative_label = relative.to_string_lossy().into_owned();
            let asset = store::exact(&db, &member)?;
            let (source, bytes) = edition.read(&member, None)?;
            scan.merge(scan_bytes_nested(&relative_label, &bytes, &live_secrets, 3));
            included.push(relative_label);
            let path = stage.path().join(&relative);
            let parent_dir = path
                .parent()
                .ok_or_else(|| failure("Export artifact path has no parent directory"))?;
            std::fs::create_dir_all(parent_dir)?;
            let mut file = File::create_new(path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            manifest.push(
                json!({"delivery":reference,"reference":member,"export_path":relative,
                "metadata":asset.body,"bytes":bytes.len(),"sha256":source.sha256}),
            );
        }
        let mut seen_reviews: BTreeSet<String> = BTreeSet::new();
        let mut seen_concern_entries: BTreeSet<String> = BTreeSet::new();
        let mut seen_check_events: BTreeSet<String> = BTreeSet::new();
        let mut seen_check_receipts: BTreeSet<String> = BTreeSet::new();
        let mut seen_check_entries: BTreeSet<String> = BTreeSet::new();
        let notes = package_review::edition_notes(&db, &edition.verified)?;
        for entry in &notes.reviews {
            if let Some(unavail) = entry["unavailable"].as_str() {
                review_concerns_and_failed_checks.push(json!({
                    "kind": "package_review_unavailable",
                    "delivery": reference,
                    "reason": unavail,
                }));
            } else if matches!(
                entry["review"]["verdict"].as_str(),
                Some("concern" | "inconclusive")
            ) {
                if let Some(review_ref) = entry["review"]["reference"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    seen_reviews.insert(review_ref.to_owned());
                }
                review_concerns_and_failed_checks.push(json!({
                    "kind": "package_review",
                    "delivery": reference,
                    "review": entry["review"]["reference"],
                    "verdict": entry["review"]["verdict"],
                    "criterion": entry["review"]["criterion"],
                    "author": entry["review"]["author"],
                    "same_basis": entry["same_basis"],
                }));
            }
        }
        if let Some(recorded_concerns) = head.body["unresolved_concerns"].as_array() {
            for concern in recorded_concerns {
                if let Some(review_ref) = concern["review"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !seen_reviews.insert(review_ref.to_owned()) {
                        continue;
                    }
                } else {
                    let serialized = serde_json::to_string(concern).unwrap_or_default();
                    if !seen_concern_entries.insert(serialized) {
                        continue;
                    }
                }
                let merged = if let Some(obj) = concern.as_object() {
                    let mut map = obj.clone();
                    map.entry("kind".to_owned())
                        .or_insert_with(|| json!("package_review"));
                    map.insert("delivery".to_owned(), json!(&reference));
                    map.entry("verdict".to_owned())
                        .or_insert_with(|| json!("concern"));
                    map.insert(
                        "source".to_owned(),
                        json!("delivery_unresolved_concerns"),
                    );
                    Value::Object(map)
                } else {
                    json!({
                        "kind": "package_review",
                        "delivery": reference,
                        "entry": concern,
                        "source": "delivery_unresolved_concerns",
                    })
                };
                review_concerns_and_failed_checks.push(merged);
            }
        }
        if !notes.reviews.is_empty() {
            reviews.insert(reference.clone(), notes.reviews);
        }
        if !notes.citations.is_empty() {
            let rows = notes
                .citations
                .iter()
                .map(|e| e.detail(&reference))
                .collect::<Result<Vec<_>>>()?;
            later_editions.insert(reference.clone(), rows);
        }
        if let Some(del_work) = head.body["work"].as_str() {
            if !receiving_checks_cache.contains_key(del_work) {
                let latest = commands::local::receiving::latest(&db, del_work)?;
                receiving_checks_cache.insert(del_work.to_owned(), latest);
            }
            if let Some(check) = receiving_checks_cache
                .get(del_work)
                .and_then(|map| map.get(&reference))
            {
                receiving_checks_by_delivery.insert(reference.clone(), check.clone());
                if check["run_succeeded"] != json!(true) {
                    if let Some(ev) = check["event"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        seen_check_events.insert(ev.to_owned());
                    }
                    if let Some(rcpt) = check["receipt"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        seen_check_receipts.insert(rcpt.to_owned());
                    }
                    review_concerns_and_failed_checks.push(json!({
                        "kind": "receiving_check_failed",
                        "delivery": reference,
                        "event": check["event"],
                        "actor": check["actor"],
                        "process_started": check["process_started"],
                        "exit_code": check["exit_code"],
                        "run_succeeded": check["run_succeeded"],
                    }));
                }
            }
        }
        if let Some(recorded_failed) = head.body["failed_checks"].as_array() {
            for failed in recorded_failed {
                let ev = failed["event"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let rcpt = failed["receipt"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(e) = ev {
                    if !seen_check_events.insert(e.to_owned()) {
                        continue;
                    }
                    if let Some(r) = rcpt {
                        seen_check_receipts.insert(r.to_owned());
                    }
                } else if let Some(r) = rcpt {
                    if !seen_check_receipts.insert(r.to_owned()) {
                        continue;
                    }
                } else {
                    let serialized = serde_json::to_string(failed).unwrap_or_default();
                    if !seen_check_entries.insert(serialized) {
                        continue;
                    }
                }
                let merged = if let Some(obj) = failed.as_object() {
                    let mut map = obj.clone();
                    let checked_delivery = map
                        .get("delivery")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    map.entry("kind".to_owned())
                        .or_insert_with(|| json!("receiving_check_failed"));
                    map.insert("delivery".to_owned(), json!(&reference));
                    if let Some(prior) = checked_delivery
                        .filter(|p| !p.is_empty() && p.as_str() != reference.as_str())
                    {
                        map.entry("checked_delivery".to_owned())
                            .or_insert_with(|| json!(prior));
                    }
                    map.entry("run_succeeded".to_owned())
                        .or_insert_with(|| json!(false));
                    map.insert("source".to_owned(), json!("delivery_failed_checks"));
                    Value::Object(map)
                } else {
                    json!({
                        "kind": "receiving_check_failed",
                        "delivery": reference,
                        "entry": failed,
                        "source": "delivery_failed_checks",
                    })
                };
                review_concerns_and_failed_checks.push(merged);
            }
        }
    }
    let operators = store::operator_review_history(
        &db,
        &deliveries.iter().map(|d| d.reference.handle()).collect(),
    )?;
    let mut value = json!({
        "deliveries": &deliveries,
        "delivery_mandates": store::delivery_mandates(&db, work)?,
        "package_reviews": &reviews,
        "receiving_checks": &receiving_checks_by_delivery,
        "review_concerns_and_failed_checks": &review_concerns_and_failed_checks,
        "later_editions_citing_this_issue": &later_editions,
        "operator_review_history": &operators,
        "artifacts": &manifest,
        "quality_verified_by_export": false,
    });
    scan.merge(crate::secret_hygiene::scan_json_value(
        "manifest.json",
        &value,
        &live_secrets,
    ));
    included.push("manifest.json".to_owned());
    let excluded_local_only = vec![
        "workspace database (neural.sqlite)".to_owned(),
        "provider credentials, key files, and host environment".to_owned(),
        "host working directory".to_owned(),
        "private persona memory, context snapshots, and undelivered drafts".to_owned(),
    ];
    let export_border = if scan.is_clean() {
        crate::secret_hygiene::ExportBorderReport::clean(
            "delivery_export",
            included,
            excluded_local_only,
        )
    } else if allow_secrets {
        crate::secret_hygiene::ExportBorderReport::overridden(
            "delivery_export",
            included,
            excluded_local_only,
            scan.findings.len(),
        )
    } else {
        return Err(failure(scan.format_block_error(
            "delivery collection export",
            "Remove secrets from exported artifacts or manifest, or explicitly override with allow_secrets=true.",
        )));
    };
    value["export_border"] = json!(&export_border);
    drop(db);
    let mut index = File::create_new(stage.path().join("manifest.json"))?;
    serde_json::to_writer_pretty(&mut index, &value)?;
    index.sync_all()?;
    drop(index);
    archive::publish_directory(stage.path(), directory)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(Exported {
        directory: directory.to_owned(),
        delivery_count: deliveries.len(),
        artifact_count: manifest.len(),
        manifest: "manifest.json",
        export_border,
        review_concerns_and_failed_checks,
    })
}
