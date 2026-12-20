use super::*;
use rusqlite::{Connection, OptionalExtension};
use serde_json::json;
use std::{collections::VecDeque, path::Path};

const PAGE_SIZE: usize = 10;
const MAX_CACHED_PERSONAS: usize = 12;
const VIEWS: [&str; 5] = ["all", "current", "superseded", "retired", "unknown"];

fn footer_action_chip(ui: &mut Ui, label: &str, tone: Option<Color32>, hover: &str) -> bool {
    let p = theme::palette(ui);
    let rich = if tone.is_some() {
        design::semibold(label, 11.5_f32)
    } else {
        design::medium(label, 11.5_f32)
    };
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let pad = egui::vec2(8.0_f32, 3.0_f32);
    let desired = egui::vec2(
        (galley.size().x + pad.x * 2.0_f32).ceil(),
        (galley.size().y + pad.y * 2.0_f32).max(22.0_f32).ceil(),
    );
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    let hovered = resp.hovered() || resp.has_focus();
    let (fill, border, fg) = if let Some(col) = tone {
        let f = if hovered {
            p.panel
                .lerp_to_gamma(col, if p.dark { 0.24_f32 } else { 0.15_f32 })
        } else {
            p.wash(col)
        };
        let ink = p.ink_on(col, f);
        (
            f,
            if hovered {
                ink.gamma_multiply(0.8_f32)
            } else {
                p.border_for(col)
            },
            ink,
        )
    } else if hovered {
        (p.hover, p.border, p.text)
    } else {
        (p.field, p.hairline, p.muted)
    };
    ui.painter().rect(
        rect,
        5.0_f32,
        fill,
        Stroke::new(0.9_f32, border),
        egui::StrokeKind::Inside,
    );
    let gh = galley.size().y;
    ui.painter().galley(
        egui::pos2(rect.left() + pad.x, rect.center().y - gh * 0.5_f32),
        galley,
        fg,
    );
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if !hover.is_empty() {
        resp = resp.on_hover_text(hover);
    }
    resp.clicked()
}

#[derive(Clone, Copy, Default, Eq, Hash, PartialEq)]
enum Filter {
    #[default]
    All,
    Current,
    Superseded,
    Retired,
    Unknown,
}

impl Filter {
    const OPTIONS: [(Self, &'static str); 5] = [
        (Self::All, "All"),
        (Self::Current, "Current"),
        (Self::Superseded, "Superseded"),
        (Self::Retired, "Retired"),
        (Self::Unknown, "Unknown"),
    ];

    fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Current => "current",
            Self::Superseded => "superseded",
            Self::Retired => "retired",
            Self::Unknown => "unknown",
        }
    }
}

type Stamp = (u64, i64, usize);

#[derive(Clone, Copy, Default)]
pub(super) struct AuthoredSummary {
    pub total_files: usize,
    pub asset_files: usize,
    pub workspace_files: usize,
    pub total_edits: usize,
    pub workspace_edits: usize,
}

pub(super) fn normalize_path_key(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./").or_else(|| s.strip_prefix('/')) {
        s = rest;
    }
    s.to_owned()
}

struct FastName {
    reference: String,
    path: String,
    ref_lower: String,
    path_lower: String,
}

impl FastName {
    fn matches(&self, query_lower: &str) -> bool {
        self.path_lower.contains(query_lower) || self.ref_lower.contains(query_lower)
    }
}

struct FastFile {
    id: String,
    is_workspace: bool,
    state: &'static str,
    last_write: i64,
    contribution_count: usize,
    authored: Value,
    current: Option<Value>,
    current_path_lower: Option<String>,
    current_ref_lower: Option<String>,
    current_uses_authored: Option<bool>,
    names: Vec<FastName>,
}

struct FastAuthoredCatalog {
    person: String,
    files: Vec<FastFile>,
    unverified_editions: usize,
}

impl FastAuthoredCatalog {
    fn total(&self) -> usize {
        self.files.len()
    }

    fn summary(&self) -> AuthoredSummary {
        let mut out = AuthoredSummary::default();
        for f in &self.files {
            out.total_files += 1;
            out.total_edits += f.contribution_count;
            if f.is_workspace {
                out.workspace_files += 1;
                out.workspace_edits += f.contribution_count;
            } else {
                out.asset_files += 1;
            }
        }
        out
    }

    fn page(
        &self,
        query: &str,
        view: &str,
        offset: usize,
        page_size: usize,
    ) -> Result<Value, String> {
        if page_size == 0 || !VIEWS.contains(&view) {
            return Err("Choose a positive page size and a known file view".into());
        }
        let term = query.trim().to_lowercase();
        let mut counts = BTreeMap::from(VIEWS.map(|v| (v, 0usize)));
        let mut rows = Vec::new();
        let mut total = 0usize;
        for file in &self.files {
            let current = file.current.as_ref();
            let matches_current = current.is_some()
                && (file
                    .current_path_lower
                    .as_deref()
                    .is_some_and(|s| s.contains(&term))
                    || file
                        .current_ref_lower
                        .as_deref()
                        .is_some_and(|s| s.contains(&term)));
            let matched = if term.is_empty() || matches_current {
                None
            } else {
                let Some(name) = file.names.iter().find(|name| name.matches(&term)) else {
                    continue;
                };
                (file.authored["reference"] != name.reference)
                    .then(|| json!({"reference": name.reference, "path": name.path}))
            };
            *counts.get_mut("all").expect("all file views") += 1;
            *counts.get_mut(file.state).expect("known file state") += 1;
            if view != "all" && view != file.state {
                continue;
            }
            if total >= offset && rows.len() < page_size {
                rows.push(json!({
                    "id": file.id,
                    "state": file.state,
                    "contribution_count": file.contribution_count,
                    "authored": file.authored,
                    "current": current,
                    "current_uses_authored": file.current_uses_authored,
                    "match": matched,
                }));
            }
            total += 1;
        }
        Ok(json!({
            "person": self.person,
            "authored_total": self.total(),
            "counts": counts,
            "total": total,
            "offset": offset,
            "page_size": page_size,
            "unverified_editions": self.unverified_editions,
            "rows": rows,
        }))
    }
}

struct GroupState {
    id: String,
    prev_revision: Option<i64>,
    prev_blob: Option<String>,
    prev_origin: Value,
    authored: Option<Value>,
    current: Option<Value>,
    names: Vec<FastName>,
    last_write: i64,
    contribution_count: usize,
}

impl GroupState {
    fn new(id: String) -> Self {
        Self {
            id,
            prev_revision: None,
            prev_blob: None,
            prev_origin: Value::Null,
            authored: None,
            current: None,
            names: Vec::new(),
            last_write: 0,
            contribution_count: 0,
        }
    }

    fn finish(mut self) -> Option<FastFile> {
        self.names.reverse();
        let authored = self.authored?;
        let current = self.current;
        let verified_head = current
            .as_ref()
            .filter(|row| row["bytes_verified"] == true && row["editor"].is_object());
        let current_uses_authored = verified_head.and_then(|row| {
            row["content_origin"]["reference"]
                .as_str()
                .map(|r| authored["reference"] == r)
        });
        let state = match current_uses_authored {
            None => "unknown",
            Some(_) if verified_head.is_some_and(|row| row["retired"] == true) => "retired",
            Some(true) => "current",
            Some(false) => "superseded",
        };
        let current_path_lower = current
            .as_ref()
            .and_then(|r| r["path"].as_str())
            .map(str::to_lowercase);
        let current_ref_lower = current
            .as_ref()
            .and_then(|r| r["reference"].as_str())
            .map(str::to_lowercase);
        Some(FastFile {
            id: self.id,
            is_workspace: false,
            state,
            last_write: self.last_write,
            contribution_count: self.contribution_count,
            authored,
            current,
            current_path_lower,
            current_ref_lower,
            current_uses_authored,
            names: self.names,
        })
    }
}

fn fast_author_catalog(db: &Connection, person: &str) -> Result<FastAuthoredCatalog, String> {
    let _ = db.execute_batch(
        "PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384;",
    );
    let known: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM versions WHERE kind='persona' AND id=?1)",
            [person],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !known {
        return Err("Choose a retained persona to inspect their files".into());
    }

    let mut stmt = db
        .prepare(
            "SELECT v.id, v.revision, v.rowid,
                    i.actor, i.work, i.state,
                    CAST(vo.bytes AS TEXT),
                    length(bo.bytes),
                    (h.revision = v.revision AND h.digest = v.digest) AS is_head
             FROM versions v
             LEFT JOIN invocations i ON i.id = v.invocation
             LEFT JOIN objects vo ON vo.digest = v.digest
             LEFT JOIN objects bo ON bo.digest = json_extract(CAST(vo.bytes AS TEXT), '$.blob')
             LEFT JOIN heads h ON h.kind = 'asset' AND h.id = v.id
             WHERE v.kind = 'asset'
               AND v.id IN (
                   SELECT DISTINCT v2.id FROM versions v2
                   JOIN invocations i2 ON i2.id = v2.invocation
                   WHERE v2.kind = 'asset' AND i2.actor = ?1
               )
             ORDER BY v.id ASC, v.revision ASC",
        )
        .map_err(|e| e.to_string())?;

    let mut rows = stmt.query([person]).map_err(|e| e.to_string())?;
    let mut files = Vec::new();
    let mut unverified_editions = 0usize;
    let mut group: Option<GroupState> = None;

    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let id: String = row.get(0).map_err(|e| e.to_string())?;
        let revision: i64 = row.get(1).map_err(|e| e.to_string())?;
        let rowid: i64 = row.get(2).map_err(|e| e.to_string())?;
        let actor: Option<String> = row.get(3).map_err(|e| e.to_string())?;
        let work: Option<String> = row.get(4).map_err(|e| e.to_string())?;
        let state: Option<String> = row.get(5).map_err(|e| e.to_string())?;
        let body_text: Option<String> = row.get(6).map_err(|e| e.to_string())?;
        let blob_len: Option<i64> = row.get(7).map_err(|e| e.to_string())?;
        let is_head: Option<i64> = row.get(8).map_err(|e| e.to_string())?;

        if group.as_ref().is_some_and(|g| g.id != id) {
            if let Some(finished) = group.take().and_then(GroupState::finish) {
                files.push(finished);
            }
        }
        let g = group.get_or_insert_with(|| GroupState::new(id.clone()));

        // A later revision invalidates any earlier row marked as head.
        if g.current.is_some() {
            g.current = None;
        }

        let reference = format!("asset:{id}@{revision}");
        let body = body_text
            .as_deref()
            .and_then(|txt| serde_json::from_str::<Value>(txt).ok())
            .filter(Value::is_object);
        let bytes = blob_len.and_then(|n| u64::try_from(n).ok());
        let path = body.as_ref().and_then(|b| b["path"].as_str());
        let blob = body.as_ref().and_then(|b| b["blob"].as_str());
        let retired = body
            .as_ref()
            .and_then(|b| b["retired"].as_bool())
            .unwrap_or(false);

        let mut editor = Value::Null;
        let mut content_origin = Value::Null;
        let mut is_content_write = false;

        if state.as_deref() == Some("accepted") {
            if let (Some(actor_str), Some(work_str), Some(b), Some(_p), Some(blob_str), Some(_sz)) = (
                actor.as_deref(),
                work.as_deref(),
                body.as_ref(),
                path,
                blob,
                bytes,
            ) {
                let organized_by = b.get("organized_by").and_then(Value::as_str);
                if revision > 1 && organized_by.is_some() {
                    if organized_by == Some(actor_str)
                        && b.get("organized_in_work")
                            .is_none_or(|v| v.as_str() == Some(work_str))
                    {
                        editor = json!({
                            "reference": reference,
                            "person": actor_str,
                            "work": work_str,
                            "tool": "asset.organize",
                        });
                        if g.prev_revision == Some(revision - 1)
                            && g.prev_blob.as_deref() == Some(blob_str)
                        {
                            content_origin = g.prev_origin.clone();
                        }
                    }
                } else if b["owner"].as_str() == Some(actor_str)
                    && b.get("last_content_author")
                        .is_none_or(|v| v.as_str() == Some(actor_str))
                    && b.get("work").is_none_or(|v| v.as_str() == Some(work_str))
                {
                    editor = json!({
                        "reference": reference,
                        "person": actor_str,
                        "work": work_str,
                        "tool": "asset.save",
                    });
                    content_origin = editor.clone();
                    is_content_write = true;
                }
            }
        }

        let row_summary = json!({
            "reference": reference,
            "revision": revision,
            "path": path,
            "sha256": bytes.and(blob),
            "bytes": bytes,
            "bytes_verified": bytes.is_some(),
            "retired": retired,
            "tool": editor["tool"],
            "editor": editor,
            "content_origin": content_origin,
        });
        if is_head == Some(1) && body.is_some() {
            g.current = Some(row_summary.clone());
        }
        g.prev_revision = Some(revision);
        g.prev_blob = blob.map(str::to_owned);
        g.prev_origin = content_origin;

        if row_summary["editor"].is_null() || bytes.is_none() {
            unverified_editions += usize::from(actor.as_deref() == Some(person));
            continue;
        }
        if let Some(p) = path {
            g.names.push(FastName {
                ref_lower: reference.to_lowercase(),
                path_lower: p.to_lowercase(),
                reference: reference.clone(),
                path: p.to_owned(),
            });
        }
        if is_content_write
            && row_summary["editor"]["person"] == person
            && row_summary["content_origin"]["person"] == person
            && row_summary["content_origin"]["reference"] == reference
        {
            g.contribution_count += 1;
            g.authored = Some(row_summary);
            g.last_write = rowid;
        }
    }

    if let Some(finished) = group.take().and_then(GroupState::finish) {
        files.push(finished);
    }

    // Include workspace-authored file writes/edits (`workspace.write`, `workspace.edit`)
    // for paths not already represented as formal library assets authored by this persona.
    let mut covered_asset_paths: BTreeSet<String> = BTreeSet::new();
    for f in &files {
        if let Some(p) = f.authored["path"].as_str() {
            covered_asset_paths.insert(normalize_path_key(p));
        }
        if let Some(p) = f.current.as_ref().and_then(|c| c["path"].as_str()) {
            covered_asset_paths.insert(normalize_path_key(p));
        }
    }

    #[derive(Deserialize)]
    struct WsEventLite {
        #[serde(default)]
        tool: Option<String>,
        #[serde(default)]
        result: Option<String>,
    }

    #[derive(Deserialize)]
    struct WsResultLite {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        sha256: Option<String>,
        #[serde(default)]
        object: Option<String>,
        #[serde(default)]
        bytes: Option<u64>,
        #[serde(default)]
        error: Option<serde::de::IgnoredAny>,
        #[serde(default)]
        success: Option<Value>,
    }

    struct WsGroup {
        path_key: String,
        total_writes: usize,
        person_writes: usize,
        last_person_seq: i64,
        authored: Option<Value>,
        current: Option<Value>,
        names: Vec<FastName>,
    }

    let mut ws_groups: BTreeMap<String, WsGroup> = BTreeMap::new();
    if let Ok(mut ws_stmt) = db.prepare(
        "SELECT e.seq, e.work, e.actor, eo.bytes
         FROM events e
         JOIN objects eo ON eo.digest = e.digest
         WHERE e.kind = 'tool_result'
           AND (
               instr(eo.bytes, CAST('workspace.write' AS BLOB)) > 0
               OR instr(eo.bytes, CAST('workspace.edit' AS BLOB)) > 0
           )
         ORDER BY e.seq ASC",
    ) {
        let mut obj_stmt = db
            .prepare("SELECT bytes FROM objects WHERE digest = ?1")
            .map_err(|e| e.to_string())?;
        let mut len_stmt = db
            .prepare("SELECT length(bytes) FROM objects WHERE digest = ?1")
            .map_err(|e| e.to_string())?;
        let mut ws_rows = ws_stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = ws_rows.next().map_err(|e| e.to_string())? {
            let seq: i64 = row.get(0).map_err(|e| e.to_string())?;
            let work: String = row
                .get::<_, Option<String>>(1)
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
            let actor: String = row
                .get::<_, Option<String>>(2)
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
            let raw_bytes: Vec<u8> = row.get(3).map_err(|e| e.to_string())?;
            let Ok(ev) = serde_json::from_slice::<WsEventLite>(&raw_bytes) else {
                continue;
            };
            let Some(tool) = ev
                .tool
                .as_deref()
                .filter(|t| *t == "workspace.write" || *t == "workspace.edit")
            else {
                continue;
            };
            let Some(result_digest) = ev
                .result
                .as_deref()
                .and_then(|r| r.strip_prefix("object:"))
                .filter(|d| !d.is_empty())
            else {
                continue;
            };
            let res_bytes: Option<Vec<u8>> = obj_stmt
                .query_row([result_digest], |r| r.get(0))
                .optional()
                .map_err(|e| e.to_string())?;
            let Some(res_bytes) = res_bytes else {
                continue;
            };
            let Ok(res) = serde_json::from_slice::<WsResultLite>(&res_bytes) else {
                continue;
            };
            let failed = res.error.is_some()
                || matches!(res.success.as_ref(), Some(Value::Bool(false)))
                || res.success.as_ref().and_then(Value::as_i64) == Some(0);
            if failed {
                continue;
            }
            let Some(path) = res.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) else {
                continue;
            };
            let Some(blob_digest) = res
                .sha256
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .or_else(|| {
                    res.object
                        .as_deref()
                        .and_then(|o| o.trim().strip_prefix("object:"))
                        .filter(|d| !d.is_empty())
                })
            else {
                continue;
            };
            let path_key = normalize_path_key(path);
            if path_key.is_empty() || covered_asset_paths.contains(&path_key) {
                continue;
            }
            let blob_len: Option<u64> = len_stmt
                .query_row([blob_digest], |r| r.get::<_, i64>(0))
                .optional()
                .map_err(|e| e.to_string())?
                .and_then(|n| u64::try_from(n).ok());
            let bytes = res.bytes.or(blob_len);
            let reference = format!("object:{blob_digest}");
            let event_ref = format!("experience:event-{seq}@1");
            let grp = ws_groups
                .entry(path_key.clone())
                .or_insert_with(|| WsGroup {
                    path_key,
                    total_writes: 0,
                    person_writes: 0,
                    last_person_seq: 0,
                    authored: None,
                    current: None,
                    names: Vec::new(),
                });
            grp.total_writes += 1;
            let rev_num = grp.total_writes as i64;
            let editor = json!({
                "reference": event_ref,
                "person": actor,
                "work": work,
                "tool": tool,
            });
            let summary = json!({
                "reference": reference,
                "event_reference": event_ref,
                "revision": rev_num,
                "path": path,
                "sha256": blob_digest,
                "bytes": bytes,
                "bytes_verified": blob_len.is_some(),
                "retired": false,
                "tool": tool,
                "workspace": true,
                "editor": editor,
                "content_origin": {
                    "reference": reference,
                    "person": actor,
                    "work": work,
                    "tool": tool,
                },
            });
            grp.current = Some(summary.clone());
            grp.names.push(FastName {
                ref_lower: reference.to_lowercase(),
                path_lower: path.to_lowercase(),
                reference,
                path: path.to_owned(),
            });
            if actor == person {
                grp.person_writes += 1;
                grp.last_person_seq = seq;
                grp.authored = Some(summary);
            }
        }
    }

    for (_, mut grp) in ws_groups {
        let Some(authored) = grp.authored else {
            continue;
        };
        grp.names.reverse();
        let current = grp.current;
        let current_uses_authored = current
            .as_ref()
            .and_then(|row| row["editor"]["person"].as_str())
            .map(|p_id| p_id == person);
        let state = match current_uses_authored {
            Some(true) => "current",
            Some(false) => "superseded",
            None => "unknown",
        };
        let current_path_lower = current
            .as_ref()
            .and_then(|r| r["path"].as_str())
            .map(str::to_lowercase);
        let current_ref_lower = current
            .as_ref()
            .and_then(|r| r["reference"].as_str())
            .map(str::to_lowercase);
        files.push(FastFile {
            id: format!("workspace:{}", grp.path_key),
            is_workspace: true,
            state,
            last_write: grp.last_person_seq,
            contribution_count: grp.person_writes,
            authored,
            current,
            current_path_lower,
            current_ref_lower,
            current_uses_authored,
            names: grp.names,
        });
    }

    files.sort_by_key(|f| std::cmp::Reverse(f.last_write));
    Ok(FastAuthoredCatalog {
        person: person.into(),
        files,
        unverified_editions,
    })
}

fn asset_touches_person(asset: &Value, person: &str) -> bool {
    let body = &asset["body"];
    body["owner"] == person
        || body["created_by"] == person
        || body["last_content_author"] == person
        || body["organized_by"] == person
}

type CatalogueResult = Result<(String, Stamp, Arc<FastAuthoredCatalog>), String>;

#[derive(Default)]
pub(in super::super) struct AuthoredFiles {
    root: PathBuf,
    person: String,
    generation: Option<u64>,
    // Scoped head revision totals for assets touching this persona plus the
    // latest asset receipt sequence so unrelated writes do not thrash reloads.
    stamp: Stamp,
    requested: Option<Stamp>,
    reader: Option<mpsc::Receiver<CatalogueResult>>,
    catalog: Option<Arc<FastAuthoredCatalog>>,
    cache: BTreeMap<String, (Stamp, Arc<FastAuthoredCatalog>)>,
    cache_lru: VecDeque<String>,
    query: String,
    filter: Filter,
    offset: usize,
    page: Option<Arc<Value>>,
    error: Option<String>,
}

impl AuthoredFiles {
    pub(super) fn total(&self) -> Option<usize> {
        self.catalog.as_deref().map(FastAuthoredCatalog::total)
    }

    pub(super) fn summary(&self) -> Option<AuthoredSummary> {
        self.catalog.as_deref().map(FastAuthoredCatalog::summary)
    }

    fn touch_lru(&mut self, person: &str) {
        if let Some(pos) = self.cache_lru.iter().position(|p| p == person) {
            self.cache_lru.remove(pos);
        }
        self.cache_lru.push_back(person.to_owned());
        while self.cache_lru.len() > MAX_CACHED_PERSONAS {
            if let Some(evicted) = self.cache_lru.pop_front() {
                self.cache.remove(&evicted);
            }
        }
    }

    pub(super) fn observe(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        person: &str,
        index: &home_index::Index,
        assets: &[Value],
        delta_ledger: &crate::desktop::delta::FileRevisionLedger,
    ) {
        if self.root != root {
            *self = Self {
                root: root.into(),
                person: person.into(),
                ..Default::default()
            };
        } else if self.person != person {
            let cache = std::mem::take(&mut self.cache);
            let cache_lru = std::mem::take(&mut self.cache_lru);
            *self = Self {
                root: root.into(),
                person: person.into(),
                cache,
                cache_lru,
                ..Default::default()
            };
        }
        let ws_revs = delta_ledger.revisions.len();
        if self.generation != Some(index.generation) || self.stamp.2 != ws_revs {
            let versions = assets
                .iter()
                .filter(|a| a["current"] == true && asset_touches_person(a, person))
                .filter_map(|a| a["revision"].as_u64())
                .fold(0u64, u64::saturating_add);
            self.stamp = (versions, index.latest_asset_receipt, ws_revs);
            self.generation = Some(index.generation);
        }
        if self.catalog.is_none() {
            if let Some((cached_stamp, cached_catalog)) = self.cache.get(person).cloned() {
                self.touch_lru(person);
                self.catalog = Some(cached_catalog);
                self.repage();
                if cached_stamp == self.stamp {
                    self.requested = Some(self.stamp);
                }
            }
        }
        if let Some(reader) = &self.reader {
            let result = match reader.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("The file catalogue reader stopped.".into())
                }
            };
            self.reader = None;
            match result {
                Ok((loaded_person, loaded_stamp, catalog)) => {
                    self.cache
                        .insert(loaded_person.clone(), (loaded_stamp, Arc::clone(&catalog)));
                    self.touch_lru(&loaded_person);
                    if loaded_person == self.person {
                        self.catalog = Some(catalog);
                        self.repage();
                    }
                }
                Err(error) => {
                    self.catalog = None;
                    self.page = None;
                    self.error = Some(error);
                }
            }
        }
        if self.requested == Some(self.stamp) {
            return;
        }
        self.requested = Some(self.stamp);
        self.error = None;
        let (tx, rx) = mpsc::channel();
        let (ctx, root, person_owned, stamp) = (
            ctx.clone(),
            self.root.clone(),
            self.person.clone(),
            self.stamp,
        );
        self.reader = Some(rx);
        std::thread::spawn(move || {
            let result = data::open(&root)
                .map_err(|e| e.to_string())
                .and_then(|db| fast_author_catalog(&db, &person_owned))
                .map(|catalog| (person_owned, stamp, Arc::new(catalog)));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    fn repage(&mut self) {
        let Some(catalog) = &self.catalog else { return };
        let fetch = |offset| catalog.page(&self.query, self.filter.key(), offset, PAGE_SIZE);
        let result = fetch(self.offset).and_then(|page| {
            let total = page["total"].as_u64().unwrap_or_default() as usize;
            let last = total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE;
            if self.offset > last {
                self.offset = last;
                fetch(last)
            } else {
                Ok(page)
            }
        });
        match result {
            Ok(page) => {
                self.page = Some(Arc::new(page));
                self.error = None;
            }
            Err(error) => {
                self.page = None;
                self.error = Some(error.to_string());
            }
        }
    }

    fn controls(&mut self, ui: &mut Ui) {
        if self.total().unwrap_or(0) == 0 {
            return;
        }
        ui.add_space(4.0_f32);
        let search_w = ui.available_width().clamp(160.0_f32, 560.0_f32);
        let (changed, _) = search_field_sized(
            ui,
            &mut self.query,
            "Search file names or paths…",
            ("profile-file-search", self.person.as_str()),
            search_w,
        );
        if changed {
            self.offset = 0;
            self.repage();
        }
        let Some(page) = self.page.clone() else {
            return;
        };
        ui.add_space(5.0_f32);
        let mut items: Vec<(Filter, &'static str, Option<usize>)> =
            Vec::with_capacity(Filter::OPTIONS.len());
        for (filter, title) in Filter::OPTIONS {
            let count = page["counts"][filter.key()].as_u64().unwrap_or_default() as usize;
            if filter != Filter::Unknown || count > 0 || self.filter == filter {
                items.push((filter, title, Some(count)));
            }
        }
        let mut filter_changed = false;
        egui::ScrollArea::horizontal()
            .id_salt(("profile-files-filter-scroll", &self.person))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                filter_changed = design::segmented_tabs(
                    ui,
                    ("profile-files-filter", &self.person),
                    &mut self.filter,
                    &items,
                    Some(TEAL),
                );
            });
        if filter_changed {
            self.offset = 0;
            self.repage();
        }
        let Some(page) = self.page.clone() else { return };
        let total = page["total"].as_u64().unwrap_or_default() as usize;
        if total > PAGE_SIZE {
            ui.add_space(4.0_f32);
            let first = self.offset + 1;
            let last = (self.offset + PAGE_SIZE).min(total);
            let range_text = if first == last {
                format!("{first} of {total} files")
            } else {
                format!("{first}–{last} of {total} files")
            };
            let (prev, next) = design::editorial_pager(
                ui,
                &range_text,
                self.offset > 0,
                self.offset + PAGE_SIZE < total,
            );
            if prev {
                self.offset = self.offset.saturating_sub(PAGE_SIZE);
                self.repage();
            } else if next {
                let last_offset = total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE;
                self.offset = (self.offset + PAGE_SIZE).min(last_offset);
                self.repage();
            }
        }
        ui.add_space(5.0_f32);
        design::divider_h(ui);
    }
}

enum Action {
    Open(String),
    History(String),
    Activity(String),
}

impl App {
    pub(super) fn profile_authored_files(&mut self, ui: &mut Ui, person: &str, page_scrolls: bool) {
        self.profile_files.controls(ui);
        if let Some(error) = self.profile_files.error.clone() {
            let mut retry = false;
            design::state_card(
                ui,
                design::StateKind::Error,
                "Couldn’t load the file catalogue",
                &error,
                |ui| {
                    if ui
                        .small_button("Retry")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        retry = true;
                    }
                },
            );
            if retry {
                self.profile_files.cache.remove(person);
                self.profile_files.requested = None;
            }
            return;
        }
        if self.profile_files.reader.is_some() {
            if self.profile_files.catalog.is_none() {
                design::state_card(
                    ui,
                    design::StateKind::Loading,
                    "Checking file contributions",
                    "Scanning verified revisions authored by this persona…",
                    |_| {},
                );
            } else {
                ui.horizontal(|ui| {
                    design::inline_calm_spinner(ui, 14.0_f32, theme::palette(ui).accent);
                    ui.weak("Checking newer file changes…");
                });
            }
        }
        let Some(page) = self.profile_files.page.clone() else {
            return;
        };
        let key = (
            "profile-authored-files",
            person,
            self.profile_files.filter,
            self.profile_files.query.as_str(),
            self.profile_files.offset,
        );
        let mut action = None;
        let mut clear_filters = false;
        scroll_section(ui, key, page_scrolls, |ui| {
            ui.add_space(6.0_f32);
            if let Some(unverified) = page["unverified_editions"].as_u64().filter(|n| *n > 0) {
                ui.label(
                    RichText::new(format!(
                        "{} in {}’s catalogue could not be verified.",
                        counted(unverified, "edition", "editions"),
                        self.label(person)
                    ))
                    .size(11.5_f32)
                    .color(theme::palette(ui).muted),
                );
                ui.add_space(4.0_f32);
            }
            let rows = page["rows"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if rows.is_empty() {
                let (title, detail, can_reset) = if self.profile_files.total() == Some(0) {
                    (
                        "No authored files yet",
                        format!("No verified file contributions by {}.", self.label(person)),
                        false,
                    )
                } else if !self.profile_files.query.trim().is_empty() {
                    (
                        "No matching files",
                        "No files match this search and filter.".to_owned(),
                        true,
                    )
                } else {
                    (
                        "No files in this view",
                        "No files match this filter.".to_owned(),
                        true,
                    )
                };
                design::state_card(ui, design::StateKind::Empty, title, &detail, |ui| {
                    if can_reset
                        && ui
                            .small_button("Reset filters")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                    {
                        clear_filters = true;
                    }
                });
                return;
            }

            let p = theme::palette(ui);
            let avail = ui.available_width().floor().max(220.0_f32);
            let cols = if avail >= 820.0_f32 { 2 } else { 1 };
            let gap = 10.0_f32;
            let usable = (avail - gap * (cols - 1) as f32).max(180.0_f32);
            let base_card_w = (usable / cols as f32).floor().max(180.0_f32);
            let remainder = if base_card_w * cols as f32 <= usable {
                (usable - base_card_w * cols as f32).floor() as usize
            } else {
                0
            };
            let pad_x = 12_i8;
            let pad_y = 10_i8;
            let base_spacing_x = ui.spacing().item_spacing.x;

            for chunk in rows.chunks(cols) {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for (col_idx, row) in chunk.iter().enumerate() {
                        let card_w =
                            base_card_w + if col_idx < remainder { 1.0_f32 } else { 0.0_f32 };
                        let inner_w = (card_w - 2.0_f32 * f32::from(pad_x)).max(140.0_f32);
                        ui.vertical(|ui| {
                            ui.set_width(card_w);
                            ui.set_max_width(card_w);
                            ui.spacing_mut().item_spacing.x = base_spacing_x;
                            ui.push_id(s(row, "id"), |ui| {
                                let path = s(&row["authored"], "path");
                                let fmt = crate::desktop::renderers::probe_path(path, None);
                                let resp = egui::Frame::new()
                                    .fill(p.panel)
                                    .stroke(Stroke::new(1.0_f32, p.border))
                                    .shadow(p.shadow())
                                    .corner_radius(8)
                                    .inner_margin(egui::Margin::symmetric(pad_x, pad_y))
                                    .show(ui, |ui| {
                                        ui.set_width(inner_w);
                                        ui.set_max_width(inner_w);
                                        self.profile_file_row(ui, person, row, &mut action);
                                    })
                                    .response;
                                design::specimen_card_chrome(
                                    ui.painter(),
                                    resp.rect,
                                    8.0_f32,
                                    Some(fmt.color),
                                    p,
                                    p.dark,
                                );
                            });
                        });
                    }
                });
                ui.add_space(10.0_f32);
            }
        });
        if clear_filters {
            self.profile_files.query.clear();
            self.profile_files.filter = Filter::All;
            self.profile_files.offset = 0;
            self.profile_files.repage();
        }
        match action {
            Some(Action::Open(reference)) => self.open_resource(ui.ctx(), reference),
            Some(Action::History(reference)) => self.open_file_history(ui.ctx(), &reference),
            Some(Action::Activity(work)) => {
                self.open_home_activity(&work);
                self.live_board.show_person_timeline(&work, person);
            }
            None => {}
        }
    }

    fn profile_file_row(
        &self,
        ui: &mut Ui,
        person: &str,
        row: &Value,
        action: &mut Option<Action>,
    ) {
        let authored = &row["authored"];
        let current = &row["current"];
        let path = s(authored, "path");
        let reference = s(authored, "reference");
        let head = current["reference"].as_str();
        let revision = authored["revision"].as_u64().unwrap_or_default();
        let p = theme::palette(ui);
        let fmt = crate::desktop::renderers::probe_path(path, None);
        let fmt_ink = p.ink_on(fmt.color, p.panel);
        let is_workspace = authored["workspace"] == true;
        let (state, tint, state_hover) = match s(row, "state") {
            "current" => (
                if is_workspace { "Workspace" } else { "Current" },
                TEAL,
                if is_workspace {
                    "The latest workspace write to this path is by this persona"
                } else {
                    "The current library file still uses this persona’s authored content"
                },
            ),
            "superseded" => (
                "Superseded",
                theme::ACCENT,
                if is_workspace {
                    "A later workspace write by another participant replaced this file"
                } else {
                    "A later write supplies the current library file"
                },
            ),
            "retired" => ("Retired", p.muted, "The current library record is retired"),
            _ => (
                "Unknown",
                p.muted,
                "The current file or its content origin could not be verified",
            ),
        };
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        let pill_hover = if ext.is_empty() {
            format!("{} ({})", fmt.display_name, fmt.discipline)
        } else {
            format!(".{ext} · {} ({})", fmt.display_name, fmt.discipline)
        };

        let path_obj = Path::new(path);
        let basename = path_obj
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(path);
        let dir_path = path_obj
            .parent()
            .and_then(|d| d.to_str())
            .filter(|d| !d.is_empty());

        // Header row: format glyph + unified probe_path format pill + bold unclipped basename + status pill
        if ui.available_width() >= 300.0_f32 {
            egui::Sides::new()
                .height(22.0_f32)
                .shrink_left()
                .spacing(6.0_f32)
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        theme::glyph(ui, Icon::Files, fmt_ink);
                        design::pill_tag(ui, fmt.tag, fmt.color, true, false)
                            .on_hover_text(&pill_hover);
                        ui.add(
                            egui::Label::new(
                                design::semibold(basename, 14.5_f32).color(p.text),
                            )
                            .truncate(),
                        )
                        .on_hover_text(path);
                    },
                    |ui| {
                        design::pill_tag(ui, state, tint, false, false).on_hover_text(state_hover);
                    },
                );
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                theme::glyph(ui, Icon::Files, fmt_ink);
                design::pill_tag(ui, fmt.tag, fmt.color, true, false).on_hover_text(&pill_hover);
                design::pill_tag(ui, state, tint, false, false).on_hover_text(state_hover);
            });
            ui.add_space(2.0_f32);
            ui.add(
                egui::Label::new(design::semibold(basename, 14.5_f32).color(p.text)).wrap(),
            )
            .on_hover_text(path);
        }
        if let Some(dir) = dir_path {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{dir}/"))
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted),
                )
                .truncate(),
            )
            .on_hover_text(path);
        }

        ui.add_space(3.0_f32);
        let writes = row["contribution_count"].as_u64().unwrap_or(1);
        let bytes = authored["bytes"].as_u64();
        let mut details = if is_workspace {
            format!("Latest workspace write by {} · write #{revision}", self.label(person))
        } else {
            format!("Latest verified write by {} · v{revision}", self.label(person))
        };
        if let Some(bytes) = bytes {
            details.push_str(&format!(" · {}", size(bytes)));
        }
        if writes > 1 {
            if is_workspace {
                details.push_str(&format!(" · {}", counted(writes, "edit", "edits")));
            } else {
                details.push_str(&format!(" · {writes} revisions"));
            }
        }
        ui.add(
            egui::Label::new(RichText::new(details).size(11.5_f32).color(p.muted)).truncate(),
        )
        .on_hover_text(reference);

        if let Some(head) = head.filter(|h| *h != reference) {
            let head_revision = current["revision"].as_u64().unwrap_or_default();
            let origin = &current["content_origin"];
            let detail = if row["state"] == "retired" {
                match origin["person"].as_str() {
                    Some(writer) => format!(
                        "Revision {head_revision} is retired · last content by {}",
                        self.label(writer)
                    ),
                    None => format!(
                        "Revision {head_revision} is retired · last content author unverified"
                    ),
                }
            } else if row["current_uses_authored"] == true {
                match current["editor"]["person"]
                    .as_str()
                    .filter(|_| current["tool"] == "asset.organize")
                {
                    Some(organizer) => format!(
                        "{} organized v{head_revision} · content from v{revision}",
                        self.label(organizer)
                    ),
                    None => format!("Revision {head_revision} retains content from v{revision}."),
                }
            } else if let Some(writer) = origin["person"].as_str() {
                format!(
                    "Current content by {} · library v{head_revision}",
                    self.label(writer)
                )
            } else {
                format!("Library v{head_revision} · current content author unverified")
            };
            ui.add(egui::Label::new(RichText::new(detail).size(11.5_f32).color(p.muted)).wrap())
                .on_hover_text(head);
            if let Some(now) = current["path"].as_str().filter(|now| *now != path) {
                let label = if row["state"] == "unknown" {
                    "Recorded path"
                } else {
                    "Latest path"
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{label}  {now}"))
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted),
                    )
                    .truncate(),
                )
                .on_hover_text(now);
            }
        }
        let matched = &row["match"];
        if let Some(earlier) = matched["reference"].as_str().filter(|r| *r != reference) {
            let version = earlier.rsplit('@').next().unwrap_or(earlier);
            let label = format!("Matching v{version} · {}", s(matched, "path"));
            if ui
                .link(RichText::new(label).size(11.5_f32))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(earlier)
                .clicked()
            {
                *action = Some(Action::Open(earlier.into()));
            }
        }

        ui.add_space(5.0_f32);
        design::divider_h(ui);
        ui.add_space(5.0_f32);

        let activity_link = authored["editor"]["work"]
            .as_str()
            .and_then(|work| self.home_index.activity(work).map(|a| (work, a.title.as_str())));

        // One clean footer: Open file/v{rev}, quiet Current/History/Event chips, right-aligned truncated activity link
        let mut activity_overflow = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            let open_label = if is_workspace {
                "Open file".to_owned()
            } else {
                format!("Open v{revision}")
            };
            if footer_action_chip(ui, &open_label, Some(fmt.color), reference) {
                *action = Some(Action::Open(reference.into()));
            }
            if let Some(head) = head.filter(|h| *h != reference) {
                let label = if is_workspace {
                    "Latest"
                } else {
                    match row["state"].as_str() {
                        Some("retired") => "Retired",
                        Some("current" | "superseded") => "Current",
                        _ => "Library",
                    }
                };
                if footer_action_chip(ui, label, None, head) {
                    *action = Some(Action::Open(head.into()));
                }
            }
            if is_workspace {
                if let Some(event_ref) = authored["event_reference"].as_str() {
                    if footer_action_chip(
                        ui,
                        "Write record",
                        None,
                        event_ref,
                    ) {
                        *action = Some(Action::Open(event_ref.into()));
                    }
                }
            } else if footer_action_chip(
                ui,
                "History",
                None,
                "View the retained revisions of this file",
            ) {
                *action = Some(Action::History(reference.into()));
            }
            if let Some((work, title)) = activity_link {
                let rem = ui.available_width();
                if rem >= 56.0_f32 {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.set_max_width(rem);
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                        if ui
                            .link(RichText::new(title).size(11.5_f32))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!("Author’s activity\n{title}\n{work}"))
                            .clicked()
                        {
                            *action = Some(Action::Activity(work.into()));
                        }
                    });
                } else {
                    activity_overflow = true;
                }
            }
        });
        if activity_overflow {
            if let Some((work, title)) = activity_link {
                ui.add_space(2.0_f32);
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                if ui
                    .link(RichText::new(title).size(11.5_f32))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Author’s activity\n{title}\n{work}"))
                    .clicked()
                {
                    *action = Some(Action::Activity(work.into()));
                }
            }
        }
    }
}
