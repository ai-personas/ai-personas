mod archive;
use super::{Moment, Page};
use crate::neural::{accepted_choice::Choice, context, store, tray, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

pub(in crate::neural) struct Asset {
    pub reference: String,
    pub path: String,
    pub blob: String,
    pub author: String,
    pub work: String,
    pub call: String,
    pub content_revision: String,
    pub created: i64,
    pub written_event: Option<i64>,
    pub write_tool: Option<String>,
    pub write_receipt: Option<i64>,
}

pub(super) struct Catalog<'a> {
    pub db: &'a Connection,
    work: &'a str,
    filter: Option<&'a str>,
    cache: HashMap<String, Option<Rc<Asset>>>,
    recent_bytes: Option<(String, Rc<Vec<u8>>)>,
    pub unattributed: usize,
}

impl<'a> Catalog<'a> {
    pub fn new(db: &'a Connection, work: &'a str, filter: Option<&'a str>) -> Self {
        Self {
            db,
            work,
            filter,
            cache: HashMap::new(),
            recent_bytes: None,
            unattributed: 0,
        }
    }

    pub fn source(&mut self, handle: &str) -> Result<Option<Rc<Asset>>> {
        let Some((id, revision)) = handle
            .strip_prefix("asset:")
            .and_then(|r| r.rsplit_once('@'))
        else {
            return Ok(None);
        };
        let Some(revision) = revision
            .parse::<i64>()
            .ok()
            .filter(|r| *r > 0 && format!("asset:{id}@{r}") == handle)
        else {
            return Ok(None);
        };
        if let Some(asset) = self.cache.get(handle) {
            return Ok(asset.clone());
        }
        let source = origin(self.db, id, revision)?;
        self.unattributed += usize::from(source.is_none());
        let source = source
            .filter(|asset| asset.work != self.work && self.filter.is_none_or(|w| w == asset.work))
            .map(Rc::new);
        self.cache.insert(handle.into(), source.clone());
        Ok(source)
    }

    pub fn bytes(&mut self, blob: &str) -> Result<Rc<Vec<u8>>> {
        if let Some((digest, bytes)) = &self.recent_bytes {
            if digest == blob {
                return Ok(bytes.clone());
            }
        }
        let bytes = Rc::new(store::bytes(self.db, blob)?);
        self.recent_bytes = Some((blob.into(), bytes.clone()));
        Ok(bytes)
    }
}

// The version's writer is the authority for the write. asset.organize preserves
// the previous revision's bytes and writer. Even an identical new save has its
// own content provenance. Historical versions need no author/work JSON fields.
pub(in crate::neural) fn origin(db: &Connection, id: &str, revision: i64) -> Result<Option<Asset>> {
    let mut latest: Option<Asset> = None;
    for number in (1..=revision).rev() {
        let Some(mut step) = revision_step(db, id, number)? else {
            return Ok(None);
        };
        if latest.as_ref().is_some_and(|last| last.blob != step.blob) {
            return Ok(None);
        }
        if step.write_tool.as_deref() == Some("asset.organize") {
            if latest.is_none() {
                latest = Some(step);
            }
        } else {
            if let Some(last) = latest {
                step.reference = last.reference;
                step.path = last.path;
                step.created = last.created;
                step.written_event = last.written_event;
            }
            return Ok(Some(step));
        }
    }
    Ok(None)
}

/// Inspect the actual writer and tool receipt of one retained revision.
/// Organization is a verified edit of the preceding record. Content writes
/// still need their accepted operation before attributing an authored edition.
pub(in crate::neural) fn revision_step(
    db: &Connection,
    id: &str,
    rev: i64,
) -> Result<Option<Asset>> {
    let version: Option<(String, String, String, String, i64)> = db
        .query_row(
            "SELECT v.digest,i.id,i.work,i.actor,v.created FROM versions v
         JOIN invocations i ON i.id=v.invocation AND i.state='accepted'
         WHERE v.kind='asset' AND v.id=?1 AND v.revision=?2",
            params![id, rev],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((digest, call, work, author, created)) = version else {
        return Ok(None);
    };
    let body: Value = store::object(db, &digest)?;
    let (Some(content), Some(path)) = (body["blob"].as_str(), body["path"].as_str()) else {
        return Ok(None);
    };
    let written = format!("asset:{id}@{rev}");
    let mut q=db.prepare_cached("SELECT e.digest,e.seq FROM events e JOIN objects b ON b.digest=e.digest
        WHERE e.work=?1 AND e.target=?2 AND e.actor=?2 AND e.invocation=?3 AND e.kind='tool_result'
        AND json_extract(CAST(b.bytes AS TEXT),'$.tool') IN ('asset.save','asset.register','asset.import','asset.organize')")?;
    let mut rows = q.query(params![work, author, call])?;
    let mut writer = None;
    while let Some(row) = rows.next()? {
        let event: Value = store::object(db, &row.get::<_, String>(0)?)?;
        let Some(result_id) = event["result"]
            .as_str()
            .and_then(|r| r.strip_prefix("object:"))
        else {
            continue;
        };
        let result: Value = store::object(db, result_id)?;
        if result["reference"] == written {
            if writer.is_some() {
                return Ok(None);
            }
            writer = Some((
                event["tool"].as_str().unwrap_or_default().to_owned(),
                result,
                row.get::<_, i64>(1)?,
            ));
        }
    }
    let previous = format!("asset:{id}@{}", rev - 1);
    let write_tool = writer.as_ref().map(|(t, _, _)| t.clone());
    let write_receipt = writer.as_ref().map(|(_, _, seq)| *seq);
    if let Some((tool, result, seq)) = &writer {
        if tool == "asset.organize" {
            if rev == 1
                || !verified_move(db, &written, &call, &author, &work, *seq)
                    .unwrap_or(false)
            {
                return Ok(None);
            }
        } else if result["blob"] != content {
            return Ok(None);
        }
    } else if rev > 1
        && store::exact(db, &previous)?.body["blob"] == content
        && (body["origin_decision"] != call
            || body["last_content_author"] != author
            || body["work"] != work
            || (body["organized_by"] == author
                && body["organized_in_work"] == work
                && body["previous_revision"] == previous))
    {
        return Ok(None);
    }
    if write_tool.as_deref() != Some("asset.organize")
        && (body["owner"] != author
            || body.get("origin_decision").is_some_and(|v| v != &call)
            || body
                .get("last_content_author")
                .is_some_and(|v| v != &author)
            || body.get("work").is_some_and(|v| v != &work))
    {
        return Ok(None);
    }
    // An import's immutable version can be observed before its outbox receipt.
    let written_event = write_receipt.filter(|_| write_tool.as_deref() != Some("asset.import"));
    Ok(Some(Asset {
        reference: written.clone(),
        path: path.into(),
        blob: content.into(),
        author,
        work,
        call,
        content_revision: written,
        created,
        written_event,
        write_tool,
        write_receipt,
    }))
}

fn verified_move(
    db: &Connection,
    written: &str,
    call: &str,
    author: &str,
    work: &str,
    receipt: i64,
) -> Result<bool> {
    let choice = Choice::load(db, author, work, call)?;
    let (op, result, seq) = choice.operation(db, "asset.organize", "reference", &json!(written))?;
    Ok(seq == receipt && choice.issued_alias(db, &op, &store::exact(db, written)?, &result)?)
}

pub(super) fn supplied(
    catalog: &mut Catalog<'_>,
    time: &Moment<'_>,
    page: &mut Page<'_>,
) -> Result<()> {
    let snapshot = time.snapshot;
    if tray::has_context_recovery(&snapshot.data) {
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    let mut read_bodies: BTreeSet<_> = tray::selected_resources(&snapshot.data)
        .iter()
        .map(std::ptr::from_ref)
        .collect();
    for event in tray::new_events(&snapshot.data) {
        if event["kind"] != "tool_result"
            || event["actor"] != snapshot.actor
            || event["target"] != snapshot.actor
        {
            continue;
        }
        let result = &event["supplied_result"];
        if let Some(tool @ ("asset.zip_members" | "asset.read_zip_text")) = event["body"]["tool"].as_str() {
            archive::observed(catalog, time, page, tool, result)?;
        }
        if matches!(
            event["body"]["tool"].as_str(),
            Some("asset.read" | "persona.read")
        ) {
            read_bodies.insert(std::ptr::from_ref(result));
        }
        if event["body"]["tool"] == "asset.search" && result["body_supplied"] == false {
            for row in result["items"].as_array().into_iter().flatten() {
                if let Some(reference) = row["reference"].as_str() {
                    if let Some(asset) = catalog.source(reference)? {
                        if row["path"] == asset.path && seen.insert(("catalog", reference, 0, 0)) {
                            page.add(
                                time,
                                &asset,
                                "catalog",
                                "metadata_supplied",
                                "catalog_row",
                                "asset.search",
                                None,
                                Value::Null,
                            );
                        }
                    }
                }
            }
        }
        if event["body"]["tool"] == "asset.find" {
            if let Some(reference) = result["reference"].as_str() {
                if let Some(asset) = catalog.source(reference)? {
                    if result["metadata"]["path"] == asset.path
                        && result["blob"] == format!("object:{}", asset.blob)
                    {
                        for excerpt in result["supplied_excerpts"].as_array().into_iter().flatten()
                        {
                            if excerpt["reference"] == reference {
                                read_bodies.insert(std::ptr::from_ref(excerpt));
                            }
                        }
                        if !seen.insert(("find", reference, 0, 0)) {
                            continue;
                        }
                        page.add(
                            time,
                            &asset,
                            "catalog",
                            "metadata_supplied",
                            "search_metadata",
                            "asset.find",
                            None,
                            Value::Null,
                        );
                    }
                }
            }
        }
    }
    for source in context::supplied_resources(&snapshot.data) {
        // The shared enumerator borrows these same frozen JSON values. Preserve
        // their event attribution even if another event echoes an identical body.
        if !read_bodies.contains(&std::ptr::from_ref(source.value)) {
            continue;
        }
        let value = source.value;
        let Some(reference) = value["reference"].as_str() else {
            continue;
        };
        let Some(asset) = catalog.source(reference)? else {
            continue;
        };
        if value["metadata"]
            .get("blob")
            .is_some_and(|b| b != &asset.blob)
        {
            continue;
        }
        let (Some(start), Some(end), Some(size)) = (
            value["range"][0].as_u64(),
            value["range"][1].as_u64(),
            value["bytes"].as_u64(),
        ) else {
            continue;
        };
        if value["range"].as_array().is_none_or(|r| r.len() != 2) || start >= end || end > size {
            continue;
        }
        let bytes = catalog.bytes(&asset.blob)?;
        if size != bytes.len() as u64 {
            continue;
        }
        let range = [start as usize, end as usize];
        let (kind, role) = if let Some(text) = value["text"].as_str() {
            if bytes[range[0]..range[1]] != *text.as_bytes() {
                continue;
            }
            (
                "text",
                if start == 0 && end == size {
                    "full_text"
                } else {
                    "text_excerpt"
                },
            )
        } else if value["image_blob"] == asset.blob && start == 0 && end == size {
            let Some(mime) = context::image_media(&bytes) else {
                continue;
            };
            if value["mime"] != mime
                || !snapshot
                    .image_blobs
                    .iter()
                    .any(|(b, m)| b == &asset.blob && m == mime)
            {
                continue;
            }
            ("image", "visual_input")
        } else {
            continue;
        };
        if seen.insert((kind, reference, start, end)) {
            let tool = if source.via == "selection" {
                "next_context.references"
            } else {
                source.via
            };
            page.add(
                time,
                &asset,
                kind,
                "body_supplied",
                role,
                tool,
                Some(range),
                json!({"file_bytes":size}),
            );
        }
    }
    Ok(())
}
