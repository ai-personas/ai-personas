use super::{failure, now, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};


#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    pub kind: String,
    pub id: String,
    pub revision: i64,
    pub digest: String,
}
impl Reference {
    pub fn handle(&self) -> String {
        format!("{}:{}@{}", self.kind, self.id, self.revision)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub reference: Reference,
    pub body: Value,
}

static VERIFIED_STORE_SCHEMAS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<PathBuf>>,
> = std::sync::OnceLock::new();

pub struct Store {
    pub root: PathBuf,
    pub db: Connection,
}

impl Store {
    pub fn create(root: &Path, initialize: impl FnOnce(&Transaction<'_>)->Result<()>) -> Result<Self> {
        let mut folders=std::fs::DirBuilder::new();
        folders.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            folders.mode(0o700);
        }
        folders.create(root)?;
        let root=root.canonicalize()?;
        let stage=tempfile::Builder::new().prefix(".personas-init-").tempdir_in(&root)?;
        let file=tempfile::NamedTempFile::new_in(stage.path())?;
        let mut db=Connection::open(file.path())?;
        // Initialize in DELETE mode so all pages flush directly into the main
        // staged file without creating -wal/-shm sidecars that would be lost
        // when persist_noclobber moves only the main file out of the tempdir.
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;
            BEGIN IMMEDIATE;
            CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO metadata VALUES('format','neural-runtime-v2');
            CREATE TABLE objects(digest TEXT PRIMARY KEY, media TEXT NOT NULL, bytes BLOB NOT NULL);
            CREATE TABLE heads(kind TEXT NOT NULL,id TEXT NOT NULL,revision INTEGER NOT NULL,digest TEXT NOT NULL REFERENCES objects(digest),PRIMARY KEY(kind,id));
            CREATE TABLE versions(kind TEXT NOT NULL,id TEXT NOT NULL,revision INTEGER NOT NULL,digest TEXT NOT NULL REFERENCES objects(digest),invocation TEXT,created INTEGER NOT NULL,PRIMARY KEY(kind,id,revision));
            CREATE INDEX version_kind_invocation ON versions(kind,invocation);
            CREATE INDEX versions_kind_created ON versions(kind,created DESC);
            CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT,work TEXT NOT NULL,actor TEXT NOT NULL,target TEXT NOT NULL,kind TEXT NOT NULL,digest TEXT NOT NULL REFERENCES objects(digest),invocation TEXT,created INTEGER NOT NULL);
            CREATE INDEX event_delivery ON events(work,target,seq);
            CREATE INDEX event_invocation_kind ON events(invocation,kind);
            CREATE INDEX events_kind_seq ON events(kind,seq);
            CREATE TABLE invocations(id TEXT PRIMARY KEY,work TEXT NOT NULL,actor TEXT NOT NULL,state TEXT NOT NULL,snapshot TEXT NOT NULL REFERENCES objects(digest),response TEXT REFERENCES objects(digest),receipt TEXT REFERENCES objects(digest),created INTEGER NOT NULL,updated INTEGER NOT NULL);
            CREATE UNIQUE INDEX one_decision_authority ON invocations(actor) WHERE state IN ('prepared','dispatched','responded');
            CREATE INDEX invocation_work ON invocations(work,created);
            CREATE INDEX invocation_actor_state ON invocations(actor,state,updated);
            CREATE INDEX invocation_state_updated ON invocations(state,updated);
            CREATE INDEX invocations_updated ON invocations(updated);
            CREATE INDEX invocations_actor_updated ON invocations(actor,updated DESC);
            CREATE TABLE outbox(id TEXT PRIMARY KEY,invocation TEXT NOT NULL REFERENCES invocations(id),ordinal INTEGER NOT NULL,work TEXT NOT NULL,actor TEXT NOT NULL,operation TEXT NOT NULL REFERENCES objects(digest),state TEXT NOT NULL,result TEXT REFERENCES objects(digest),UNIQUE(invocation,ordinal));
            CREATE INDEX pending_outbox ON outbox(state,invocation,ordinal);
            CREATE INDEX outbox_invocation ON outbox(invocation,ordinal);
            CREATE TABLE controls(scope TEXT PRIMARY KEY,state TEXT NOT NULL,revision INTEGER NOT NULL,reason TEXT NOT NULL,updated INTEGER NOT NULL);
            CREATE TABLE asset_index(id TEXT PRIMARY KEY,path TEXT NOT NULL,owner TEXT NOT NULL,cues TEXT NOT NULL);
            CREATE INDEX asset_paths ON asset_index(path);
            CREATE TABLE provider_outputs(receipt TEXT PRIMARY KEY REFERENCES objects(digest),digest TEXT NOT NULL,bytes BLOB NOT NULL);
            COMMIT;")?;
        let transaction=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        initialize(&transaction)?;
        transaction.commit()?;
        db.close().map_err(|(_,e)|e)?;
        file.as_file().sync_all()?;
        let db_path = root.join("neural.sqlite");
        file.persist_noclobber(&db_path).map_err(|e|e.error)?;
        #[cfg(unix)]
        std::fs::File::open(&root)?.sync_all()?;
        if let Some(cache) = VERIFIED_STORE_SCHEMAS.get() {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&db_path);
        }
        Self::open(&root)
    }

    pub fn open(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let db_path = root.join("neural.sqlite");
        let mut db = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(30))?;
        db.execute_batch(
            "PRAGMA trusted_schema = OFF; PRAGMA journal_size_limit = 67108864; PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -32768; PRAGMA mmap_size = 268435456;",
        )?;
        let schema_verified = {
            let cache = VERIFIED_STORE_SCHEMAS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.contains(&db_path)
        };
        if !schema_verified {
            let format: String =
                db.query_row("SELECT value FROM metadata WHERE key='format'", [], |r| {
                    r.get(0)
                })?;
            if format != "neural-runtime-v2" {
                return Err(failure("unsupported neural runtime format"));
            }
            let journal_mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            let journal_mode = if journal_mode.eq_ignore_ascii_case("wal") {
                journal_mode
            } else {
                db.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?
            };
            if !journal_mode.eq_ignore_ascii_case("wal") {
                return Err(failure(format!(
                    "SQLite WAL journal mode is required, but database reported '{journal_mode}'"
                )));
            }
            let indexed: i64 = db.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN (
                    'invocation_actor_state',
                    'event_invocation_kind',
                    'invocation_state_updated',
                    'version_kind_invocation',
                    'outbox_invocation',
                    'events_kind_seq',
                    'invocations_updated',
                    'invocations_actor_updated',
                    'versions_kind_created'
                )",
                [],
                |r| r.get(0),
            )?;
            let has_provider_outputs: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='provider_outputs')",
                [],
                |r| r.get(0),
            )?;
            if indexed < 9 || !has_provider_outputs {
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if indexed < 9 {
                    tx.execute_batch(
                        "CREATE INDEX IF NOT EXISTS invocation_actor_state ON invocations(actor,state,updated);
                         CREATE INDEX IF NOT EXISTS event_invocation_kind ON events(invocation,kind);
                         CREATE INDEX IF NOT EXISTS invocation_state_updated ON invocations(state,updated);
                         CREATE INDEX IF NOT EXISTS version_kind_invocation ON versions(kind,invocation);
                         CREATE INDEX IF NOT EXISTS outbox_invocation ON outbox(invocation,ordinal);
                         CREATE INDEX IF NOT EXISTS events_kind_seq ON events(kind, seq);
                         CREATE INDEX IF NOT EXISTS invocations_updated ON invocations(updated);
                         CREATE INDEX IF NOT EXISTS invocations_actor_updated ON invocations(actor, updated DESC);
                         CREATE INDEX IF NOT EXISTS versions_kind_created ON versions(kind, created DESC);",
                    )?;
                }
                if !has_provider_outputs {
                    tx.execute_batch(
                        "CREATE TABLE IF NOT EXISTS provider_outputs(
                            receipt TEXT PRIMARY KEY REFERENCES objects(digest),
                            digest TEXT NOT NULL,
                            bytes BLOB NOT NULL
                        );",
                    )?;
                }
                tx.commit()?;
            }
            let cache = VERIFIED_STORE_SCHEMAS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() > 512 {
                guard.clear();
            }
            guard.insert(db_path);
        }
        Ok(Self { root, db })
    }

    pub fn transaction<T>(&mut self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    pub fn snapshot<T>(&mut self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    pub fn control(&mut self, scope: &str, state: &str, reason: &str, origin: super::controls::Origin<'_>) -> Result<Reference> {
        self.transaction(|db| super::controls::change(db, scope, state, reason, origin, None))
    }

    pub fn status(&mut self) -> Result<Value> {
        self.snapshot(|db| status(db))
    }

    pub fn checkpoint_passive(&self) -> Result<()> {
        self.db
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
        Ok(())
    }

    pub fn checkpoint_truncate(&self) -> Result<()> {
        self.db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

/// An operator inspection needs neither a writable database nor a runner lock.
/// The first read pins a single version for every receipt and model in the view.
/// Dropping the connection releases the read transaction.
pub fn open_inspection(root: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(root.join("neural.sqlite"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -16384; PRAGMA mmap_size = 268435456; BEGIN DEFERRED;")?;
    let format: String = db.query_row("SELECT value FROM metadata WHERE key='format'", [], |row| row.get(0))?;
    if format != "neural-runtime-v2" { return Err(failure("Unsupported workspace format")); }
    Ok(db)
}

/// Read the workspace projection inside the caller's existing transaction.
/// Desktop inspection can therefore combine status, messages and artifact
/// metadata at one SQLite snapshot without acquiring the execution writer.
pub fn status(db: &Connection) -> Result<Value> {
    let mut invocations = db.prepare("SELECT state,COUNT(*) FROM invocations GROUP BY state")?;
    let counts = invocations.query_map([], |r| Ok((r.get::<_, String>(0)?,r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<std::collections::BTreeMap<_,_>,_>>()?;
    let mut effects = db.prepare("SELECT state,COUNT(*) FROM outbox GROUP BY state")?;
    let effect_counts = effects.query_map([], |r| Ok((r.get::<_, String>(0)?,r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<std::collections::BTreeMap<_,_>,_>>()?;
    let mut scopes=db.prepare("SELECT scope FROM controls ORDER BY scope")?;
    let scopes=scopes.query_map([],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
    let controls=scopes.iter().map(|scope|super::controls::current(db,scope)).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect::<Vec<_>>();
    let outcomes=list(db,"outcome")?;
    let ownership=super::handoff::ownership(db,&outcomes)?;
    let (requests, unavailable) = super::human_requests::register::workspace(db)?;
    let mut status = json!({"format":"neural-runtime-v2","personas":list(db,"persona")?,
        "work":list(db,"work")?,"participation":list(db,"participation")?,
        "human_task_roles":list(db,"human_task_role")?,
        "installations":list(db,"installation")?,
        "development":list(db,"development")?,"question_applications":super::development::applications(db,None,None)?,
        "acceptances":list(db,"acceptance")?,"delivery_reviews":delivery_reviews(db)?,"delivery_package_reviews":delivery_package_reviews(db)?,"delivery_mandates":delivery_mandates(db,None)?,
        "agreements":list(db,"agreement")?,"agreement_positions":list(db,"agreement_position")?,
        "outcomes":outcomes,"outcome_ownership":ownership,"handoffs":super::handoff::offers(db,None)?,"deliveries":list(db,"delivery")?,"human_requests":requests,
        "jobs":job_index(db,false)?,
        "invocations":counts,"operations":effect_counts,"controls":controls,
        "meaning":"Stored activity, authored judgments and retained deliveries; not an independent quality verdict."});
    if !unavailable.is_empty() {
        status["unavailable_human_requests"] = json!(unavailable);
    }
    Ok(status)
}

/// Human reviews apply to the exact delivered revision. The committed write
/// order also covers older review records that had no timestamp in their body.
/// Recover the brief that actually reached the accepted authoring call, including
/// for earlier deliveries whose immutable body stored only the activity ID.
pub fn delivery_mandates(db: &Connection, work: Option<&str>) -> Result<std::collections::BTreeMap<String, Value>> {
    let mut query = db.prepare("SELECT h.id,h.revision,i.work,w.revision,i.snapshot,
        json_extract(CAST(s.bytes AS TEXT),'$.data.work.reference')
        FROM heads h JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision
        JOIN objects b ON b.digest=h.digest JOIN invocations i ON i.id=v.invocation AND i.state='accepted'
        JOIN objects s ON s.digest=i.snapshot JOIN heads w ON w.kind='work' AND w.id=i.work
        WHERE h.kind='delivery' AND (?1 IS NULL OR i.work=?1)
        AND i.work=json_extract(CAST(b.bytes AS TEXT),'$.work') AND i.actor=json_extract(CAST(b.bytes AS TEXT),'$.owner')
        AND i.id=json_extract(CAST(s.bytes AS TEXT),'$.invocation')")?;
    let pairs = query.query_map([work], |r| {
        let version: String = r.get(5)?;
        let current = format!("work:{}@{}",r.get::<_,String>(2)?,r.get::<_,i64>(3)?);
        Ok((format!("delivery:{}@{}",r.get::<_,String>(0)?,r.get::<_,i64>(1)?),
            json!({"delivered_under":version,"current_brief":current,"same_revision":version==current,
                "original_input":format!("object:{}",r.get::<_,String>(4)?)})))
    })?.collect::<std::result::Result<_,_>>()?;
    Ok(pairs)
}

// Keep the latest disposition used in the activity view and the complete
// history used by the package inspector on the same immutable review records.
fn visit_delivery_reviews(db:&Connection,mut visit:impl FnMut(&str,Value))->Result<()> {
    let mut query=db.prepare("SELECT id,revision,digest,created FROM versions WHERE kind='acceptance' ORDER BY rowid")?;
    let mut rows=query.query([])?;
    while let Some(row)=rows.next()? {
        let id:String=row.get(0)?;
        let revision:i64=row.get(1)?;
        let review:Value=object(db,&row.get::<_,String>(2)?)?;
        let delivery=review["delivery"].as_str().ok_or_else(||failure("Review is missing its exact delivery"))?;
        visit(delivery,json!({"reference":format!("acceptance:{id}@{revision}"),"reviewer":review["user"],
            "accepted":review["accepted"],"reason":review["reason"],"created":row.get::<_,i64>(3)?,
            "reviewed_brief":review["reviewed_brief"],"brief_at_review":review["brief_at_review"]}));
    }
    Ok(())
}

pub fn delivery_reviews(db:&Connection)->Result<std::collections::BTreeMap<String,Value>> {
    let mut latest=std::collections::BTreeMap::<String,Value>::new();
    visit_delivery_reviews(db,|delivery,mut review|{
        let count=latest.get(delivery).and_then(|v|v["decision_count"].as_u64()).unwrap_or(0);
        review["decision_count"]=json!(count+1);
        latest.insert(delivery.to_owned(),review);
    })?;
    Ok(latest)
}

pub(super) fn operator_review_history(db:&Connection,deliveries:&std::collections::BTreeSet<String>)->Result<std::collections::BTreeMap<String,Vec<Value>>>{
    let mut history=std::collections::BTreeMap::new();
    visit_delivery_reviews(db,|delivery,review|{
        if deliveries.contains(delivery){history.entry(delivery.to_owned()).or_insert_with(Vec::new).push(review);}
    })?;
    Ok(history)
}

/// Read-only verdict count summary per issued delivery from current head
/// `package_review` records targeting the delivery and pre-issue
/// `package_review:*` handles explicitly cited in current head `delivery`
/// records (`reviews` and `evidence`). Companion to operator `delivery_reviews`.
pub fn delivery_package_reviews(
    db: &Connection,
) -> Result<std::collections::BTreeMap<String, Value>> {
    fn add_verdict(
        counts: &mut std::collections::BTreeMap<String, (u64, u64, u64, u64)>,
        seen: &mut std::collections::BTreeSet<(String, String)>,
        delivery: String,
        review_ref: String,
        verdict: Option<String>,
    ) {
        if !seen.insert((delivery.clone(), review_ref)) {
            return;
        }
        let entry = counts.entry(delivery).or_default();
        entry.0 += 1;
        match verdict.as_deref() {
            Some("supported") => entry.1 += 1,
            Some("concern") => entry.2 += 1,
            Some("inconclusive") => entry.3 += 1,
            _ => {}
        }
    }

    let mut counts = std::collections::BTreeMap::<String, (u64, u64, u64, u64)>::new();
    let mut seen = std::collections::BTreeSet::<(String, String)>::new();

    // Post-issue `package_review` heads whose `$.subject.delivery` targets a delivery.
    let mut query = db.prepare(
        "SELECT
            h.id,
            h.revision,
            CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN
                CASE WHEN json_type(CAST(o.bytes AS TEXT),'$.subject.delivery')='text'
                     THEN json_extract(CAST(o.bytes AS TEXT),'$.subject.delivery') END
            END,
            CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN
                CASE WHEN json_type(CAST(o.bytes AS TEXT),'$.verdict')='text'
                     THEN json_extract(CAST(o.bytes AS TEXT),'$.verdict') END
            END
         FROM heads h
         JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision AND v.digest=h.digest
         JOIN objects o ON o.digest=h.digest
         WHERE h.kind='package_review'",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let Some(delivery) = row.get::<_, Option<String>>(2)? else {
            continue;
        };
        if delivery.is_empty() {
            continue;
        }
        let review_id: String = row.get(0)?;
        let review_rev: i64 = row.get(1)?;
        let review_ref = format!("package_review:{review_id}@{review_rev}");
        let verdict = row.get::<_, Option<String>>(3)?;
        add_verdict(&mut counts, &mut seen, delivery, review_ref, verdict);
    }

    // Pre-issue `package_review:*` handles explicitly cited in current head
    // `delivery` records (`body["reviews"]` and `package_review:` refs in `body["evidence"]`).
    let mut delivery_query = db.prepare(
        "SELECT h.id, h.revision, o.bytes
         FROM heads h
         JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision AND v.digest=h.digest
         JOIN objects o ON o.digest=h.digest
         WHERE h.kind='delivery'",
    )?;
    let mut cited_verdict_query = db.prepare(
        "SELECT
            CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN
                CASE WHEN json_type(CAST(o.bytes AS TEXT),'$.verdict')='text'
                     THEN json_extract(CAST(o.bytes AS TEXT),'$.verdict') END
            END
         FROM versions v
         JOIN objects o ON o.digest=v.digest
         WHERE v.kind='package_review' AND v.id=?1 AND v.revision=?2
           AND json_valid(CAST(o.bytes AS TEXT))",
    )?;
    let mut delivery_rows = delivery_query.query([])?;
    while let Some(row) = delivery_rows.next()? {
        let delivery_id: String = row.get(0)?;
        let delivery_rev: i64 = row.get(1)?;
        let bytes: Vec<u8> = row.get(2)?;
        let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let delivery_ref = format!("delivery:{delivery_id}@{delivery_rev}");
        let reviews_val = &body["reviews"];
        let evidence_val = &body["evidence"];
        let cited_refs = reviews_val
            .as_str()
            .into_iter()
            .chain(
                reviews_val
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
            .chain(evidence_val.as_str().into_iter())
            .chain(
                evidence_val
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            );
        for raw_ref in cited_refs {
            let Some(rest) = raw_ref.strip_prefix("package_review:") else {
                continue;
            };
            let Some((rev_id, rev_str)) = rest.rsplit_once('@') else {
                continue;
            };
            if rev_id.is_empty() {
                continue;
            }
            let Ok(rev_num) = rev_str.parse::<i64>() else {
                continue;
            };
            if rev_num <= 0 {
                continue;
            }
            let review_ref = format!("package_review:{rev_id}@{rev_num}");
            if review_ref != raw_ref {
                continue;
            }
            let key = (delivery_ref.clone(), review_ref);
            if seen.contains(&key) {
                continue;
            }
            let Some(verdict) = cited_verdict_query
                .query_row(params![rev_id, rev_num], |r| r.get::<_, Option<String>>(0))
                .optional()?
            else {
                continue;
            };
            add_verdict(&mut counts, &mut seen, key.0, key.1, verdict);
        }
    }

    Ok(counts
        .into_iter()
        .map(|(delivery, (total, supported, concern, inconclusive))| {
            (
                delivery,
                json!({
                    "total": total,
                    "supported": supported,
                    "concern": concern,
                    "inconclusive": inconclusive,
                }),
            )
        })
        .collect())
}

const BLOB_CACHE_SHARDS: usize = 16;
const BLOB_SHARD_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct VerifiedBlobShard {
    entries: std::collections::VecDeque<(String, std::sync::Arc<[u8]>)>,
    total_bytes: usize,
}

impl VerifiedBlobShard {
    fn get(&mut self, digest: &str) -> Option<std::sync::Arc<[u8]>> {
        let pos = self.entries.iter().position(|(d, _)| d == digest)?;
        if pos + 1 < self.entries.len() {
            let entry = self.entries.remove(pos)?;
            let arc = std::sync::Arc::clone(&entry.1);
            self.entries.push_back(entry);
            Some(arc)
        } else {
            Some(std::sync::Arc::clone(&self.entries[pos].1))
        }
    }

    fn insert(&mut self, digest: String, data: std::sync::Arc<[u8]>) {
        if data.len() > BLOB_SHARD_MAX_BYTES {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(d, _)| d == &digest) {
            let entry = self.entries.remove(pos).unwrap();
            self.entries.push_back(entry);
            return;
        }
        while self.total_bytes + data.len() > BLOB_SHARD_MAX_BYTES && !self.entries.is_empty() {
            if let Some((_, evicted)) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
            }
        }
        self.total_bytes += data.len();
        self.entries.push_back((digest, data));
    }
}

static VERIFIED_BLOB_CACHE: std::sync::OnceLock<[std::sync::Mutex<VerifiedBlobShard>; BLOB_CACHE_SHARDS]> =
    std::sync::OnceLock::new();

fn blob_cache_shard(digest: &str) -> &'static std::sync::Mutex<VerifiedBlobShard> {
    let shards = VERIFIED_BLOB_CACHE.get_or_init(|| {
        std::array::from_fn(|_| std::sync::Mutex::new(VerifiedBlobShard::default()))
    });
    let first = digest.as_bytes().first().copied().unwrap_or(0);
    let nibble = match first {
        b'0'..=b'9' => (first - b'0') as usize,
        b'a'..=b'f' => (first - b'a' + 10) as usize,
        b'A'..=b'F' => (first - b'A' + 10) as usize,
        _ => (first as usize) & 0x0f,
    };
    &shards[nibble & (BLOB_CACHE_SHARDS - 1)]
}

pub(super) fn put_prehashed_bytes(
    db: &Connection,
    digest: &str,
    media: &str,
    bytes: &[u8],
) -> Result<()> {
    insert_bytes(db, digest, media, bytes)?;
    if bytes.len() <= BLOB_SHARD_MAX_BYTES {
        let mut shard = blob_cache_shard(digest)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        shard.insert(digest.to_owned(), std::sync::Arc::<[u8]>::from(bytes));
    }
    Ok(())
}

pub fn put_bytes(db: &Connection, media: &str, bytes: &[u8]) -> Result<String> {
    let digest = crate::store::sha256_bytes(bytes);
    put_prehashed_bytes(db, &digest, media, bytes)?;
    Ok(digest)
}

pub(super) fn insert_bytes(db: &Connection, digest: &str, media: &str, bytes: &[u8]) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "INSERT INTO objects(digest,media,bytes) VALUES(?1,?2,?3) ON CONFLICT(digest) DO NOTHING",
    )?;
    Ok(stmt.execute(params![digest, media, bytes])? == 1)
}

fn is_snapshot_envelope(root: &Value) -> bool {
    let Some(obj) = root.as_object() else {
        return false;
    };
    obj.get("contract_object").is_some_and(Value::is_string)
        && obj.get("invocation").is_some_and(Value::is_string)
        && obj.get("participation_revision").is_some_and(Value::is_i64)
        && obj.get("supplied_references").is_some_and(Value::is_array)
        && obj.get("tool_names").is_some_and(Value::is_array)
        && obj.get("data").is_some_and(Value::is_object)
}

fn is_snapshot_json(root: &Value) -> bool {
    is_snapshot_envelope(root) && root.get("data_refs").is_none()
}

pub fn put<T: Serialize>(db: &Connection, value: &T) -> Result<String> {
    let raw = serde_json::to_vec(value)?;
    if raw.len() >= 1024 && raw.windows(18).any(|w| w == br#""contract_object":"#) {
        if let Ok(mut root) = serde_json::from_slice::<Value>(&raw) {
            if is_snapshot_json(&root) {
                let mut data_refs = serde_json::Map::new();
                let mut keys_to_remove: Vec<String> = Vec::new();
                let mut stubs: Vec<(String, Value)> = Vec::new();
                if let Some(data_map) = root.get("data").and_then(Value::as_object) {
                    for (k, v) in data_map {
                        // Allowlist only large, repeated snapshot.data fields that are never
                        // scanned by SQL `instr`/`json_extract`/`json_each` queries (or keep
                        // minimal inline stubs for the exact SQL paths queried across the repo).
                        let inline_stub = match k.as_str() {
                            "work" => Some(json!({
                                "reference": v.get("reference").cloned().unwrap_or(Value::Null)
                            })),
                            "identity" => Some(json!({
                                "id": v.get("id").cloned().unwrap_or(Value::Null),
                                "active_model": v.get("active_model").cloned().unwrap_or(Value::Null)
                            })),
                            "baseline_character" => Some(json!({
                                "reference": v.get("reference").cloned().unwrap_or(Value::Null)
                            })),
                            "available_tools"
                            | "available_tool_names"
                            | "workspace_installed_tools"
                            | "workspace_recent_files"
                            | "peers"
                            | "context_accounting"
                            | "active_character_cue"
                            | "outcomes"
                            | "outcomes_summary"
                            | "deliveries_summary" => None,
                            _ => continue,
                        };
                        let field_bytes = serde_json::to_vec(v)?;
                        if field_bytes.len() < 256 {
                            continue;
                        }
                        let ref_digest = put_bytes(
                            db,
                            "application/vnd.ap.snap-field+json",
                            &field_bytes,
                        )?;
                        data_refs.insert(k.clone(), Value::String(ref_digest));
                        if let Some(stub) = inline_stub {
                            stubs.push((k.clone(), stub));
                        } else {
                            keys_to_remove.push(k.clone());
                        }
                    }
                }
                if !data_refs.is_empty() {
                    if let Some(data_map) = root.get_mut("data").and_then(Value::as_object_mut) {
                        for k in keys_to_remove {
                            data_map.remove(&k);
                        }
                        for (k, stub) in stubs {
                            data_map.insert(k, stub);
                        }
                    }
                    if let Some(obj) = root.as_object_mut() {
                        obj.insert("data_refs".into(), Value::Object(data_refs));
                    }
                    return put_bytes(db, "application/json", &serde_json::to_vec(&root)?);
                }
            }
        }
    }
    put_bytes(db, "application/json", &raw)
}

/// Check the length of the retained file without loading it into a preview.
/// A missing row is not a zero-byte file. Other database errors keep their cause.
pub(super) fn file_size(db: &Connection, path: &str, digest: &str) -> Result<u64> {
    let mut stmt = db.prepare_cached("SELECT length(bytes) FROM objects WHERE digest=?1")?;
    let length: i64 = stmt
        .query_row([digest], |r| r.get(0))
        .optional()?
        .ok_or_else(|| failure(format!("Missing retained file bytes for {path} (object:{digest})")))?;
    Ok(length.try_into()?)
}

pub fn bytes_arc(db: &Connection, digest: &str) -> Result<std::sync::Arc<[u8]>> {
    let cached = {
        let mut shard = blob_cache_shard(digest)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        shard.get(digest)
    };
    if let Some(arc) = cached {
        let mut exists_stmt =
            db.prepare_cached("SELECT 1 FROM objects WHERE digest=?1")?;
        if exists_stmt.exists([digest])? {
            return Ok(arc);
        }
    }
    let mut stmt = db.prepare_cached("SELECT bytes FROM objects WHERE digest=?1")?;
    let raw: Vec<u8> = stmt
        .query_row([digest], |r| r.get(0))
        .optional()?
        .ok_or_else(|| failure(format!("Missing retained object: object:{digest}")))?;
    if crate::store::sha256_bytes(&raw) != digest {
        return Err(failure("retained object digest mismatch"));
    }
    let arc: std::sync::Arc<[u8]> = std::sync::Arc::from(raw);
    if arc.len() <= BLOB_SHARD_MAX_BYTES {
        let mut shard = blob_cache_shard(digest)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        shard.insert(digest.to_owned(), std::sync::Arc::clone(&arc));
    }
    Ok(arc)
}

pub fn bytes(db: &Connection, digest: &str) -> Result<Vec<u8>> {
    Ok(bytes_arc(db, digest)?.to_vec())
}

pub fn object<T: serde::de::DeserializeOwned>(db: &Connection, digest: &str) -> Result<T> {
    let raw = bytes_arc(db, digest)?;
    if raw.windows(12).any(|w| w == br#""data_refs":"#) {
        let mut val: Value = serde_json::from_slice(&raw)?;
        if is_snapshot_envelope(&val) {
            if let Some(Value::Object(refs)) =
                val.as_object_mut().and_then(|m| m.remove("data_refs"))
            {
                if let Some(data_map) = val.get_mut("data").and_then(Value::as_object_mut) {
                    for (k, ref_val) in refs {
                        let ref_digest = ref_val
                            .as_str()
                            .ok_or_else(|| failure("invalid snapshot data_ref digest"))?;
                        let field_raw = bytes_arc(db, ref_digest)?;
                        let field_val: Value = serde_json::from_slice(&field_raw)?;
                        data_map.insert(k, field_val);
                    }
                }
                return Ok(serde_json::from_value(val)?);
            }
        }
    }
    Ok(serde_json::from_slice(&raw)?)
}

/// Compare an invocation's retained objects to the record written when the
/// provider completed. Adoption and read-only comparisons share this binding.
pub(super) fn verify_completion(
    db: &Connection, call: &str, actor: &str, work: &str, snapshot: &str,
    response: &str, receipt: &str, disposition: &str,
) -> Result<()> {
    let record = required(db, "provider_completion", call)?;
    if record.reference.revision != 1 || !written_by(db, &record, call)? {
        return Err(failure("Missing original completion record written for this invocation"));
    }
    let terminal = record.body;
    if terminal["actor"] != actor || terminal["work"] != work || terminal["invocation"] != call
        || terminal["response"] != format!("object:{response}") || terminal["snapshot"] != format!("object:{snapshot}")
        || terminal["receipt"] != format!("object:{receipt}") || terminal["disposition"] != disposition {
        return Err(failure("The retained decision, input or receipt differs from the observed provider completion"));
    }
    Ok(())
}
pub fn head(db: &Connection, kind: &str, id: &str) -> Result<Option<Record>> {
    let mut stmt =
        db.prepare_cached("SELECT revision,digest FROM heads WHERE kind=?1 AND id=?2")?;
    let row: Option<(i64, String)> = stmt
        .query_row(params![kind, id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    row.map(|(revision, digest)| {
        Ok(Record {
            body: object(db, &digest)?,
            reference: Reference {
                kind: kind.into(),
                id: id.into(),
                revision,
                digest,
            },
        })
    })
    .transpose()
}
pub fn required(db: &Connection, kind: &str, id: &str) -> Result<Record> {
    head(db, kind, id)?.ok_or_else(|| failure(format!("missing {kind}:{id}")))
}
pub(super) fn open_activity(db: &Connection, work: &str) -> Result<Record> {
    let activity = required(db, "work", work)?;
    if activity.body["phase"] == "dissolved" {
        return Err(failure("This activity has ended. Reopen it before starting new work"));
    }
    Ok(activity)
}
pub fn exact(db: &Connection, handle: &str) -> Result<Record> {
    if handle.starts_with("http://") || handle.starts_with("https://") {
        return Err(failure(
            "reference must be a retained handle (kind:id@revision), not a raw URL; cite the retained experience or record handle from web.search/web.browse/web.fetch instead",
        ));
    }
    let (kind, rest) = handle
        .split_once(':')
        .ok_or_else(|| failure("reference requires kind:id@revision"))?;
    let (id, revision) = rest
        .rsplit_once('@')
        .ok_or_else(|| failure("reference requires an exact revision"))?;
    let revision: i64 = revision.parse()?;
    let mut stmt = db.prepare_cached(
        "SELECT digest FROM versions WHERE kind=?1 AND id=?2 AND revision=?3",
    )?;
    let digest: String = stmt
        .query_row(params![kind, id, revision], |r| r.get(0))
        .optional()?
        .ok_or_else(|| {
            failure(format!(
                "No retained version matches exact reference {handle}; copy its observed handle or search its path/cues"
            ))
        })?;
    Ok(Record {
        body: object(db, &digest)?,
        reference: Reference {
            kind: kind.into(),
            id: id.into(),
            revision,
            digest,
        },
    })
}
pub(super) fn written_by(db: &Connection, record: &Record, call: &str) -> Result<bool> {
    let r = &record.reference;
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM versions WHERE kind=?1 AND id=?2 AND revision=?3 AND digest=?4 AND invocation=?5)",
        params![r.kind,r.id,r.revision,r.digest,call],|row| row.get(0))?)
}

pub fn list(db: &Connection, kind: &str) -> Result<Vec<Record>> {
    let mut statement =
        db.prepare("SELECT id,revision,digest FROM heads WHERE kind=?1 ORDER BY id")?;
    let rows = statement
        .query_map([kind], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(id, revision, digest)| {
            Ok(Record {
                body: object(db, &digest)?,
                reference: Reference {
                    kind: kind.into(),
                    id,
                    revision,
                    digest,
                },
            })
        })
        .collect()
}

/// Select current records by their recorded activity, keeping the immutable body verification.
pub fn in_work(db: &Connection, kind: &str, work: &str) -> Result<Vec<Record>> {
    let mut query=db.prepare("SELECT h.id,h.revision,h.digest FROM heads h JOIN objects o ON h.digest=o.digest
        WHERE h.kind=?1 AND json_extract(CAST(o.bytes AS TEXT),'$.work')=?2 ORDER BY h.id")?;
    let rows=query.query_map(params![kind,work],|row|Ok(Reference{kind:kind.into(),id:row.get(0)?,revision:row.get(1)?,digest:row.get(2)?}))?;
    rows.map(|row|{let reference=row?;Ok(Record{body:object(db,&reference.digest)?,reference})}).collect()
}

/// Call only inside the decision transaction. Expected zero means creation.
pub fn write<T: Serialize>(
    db: &Connection,
    kind: &str,
    id: &str,
    expected: i64,
    value: &T,
    invocation: Option<&str>,
) -> Result<Reference> {
    let current = head(db, kind, id)?;
    if current.as_ref().map_or(0, |r| r.reference.revision) != expected {
        return Err(failure(format!(
            "stale {kind}:{id}; expected revision {expected}"
        )));
    }
    let revision = expected
        .checked_add(1)
        .ok_or_else(|| failure("revision overflow"))?;
    let digest = put(db, value)?;
    db.execute("INSERT INTO heads VALUES(?1,?2,?3,?4) ON CONFLICT(kind,id) DO UPDATE SET revision=excluded.revision,digest=excluded.digest",params![kind,id,revision,digest])?;
    db.execute(
        "INSERT INTO versions VALUES(?1,?2,?3,?4,?5,?6)",
        params![kind, id, revision, digest, invocation, now()],
    )?;
    Ok(Reference {
        kind: kind.into(),
        id: id.into(),
        revision,
        digest,
    })
}

pub fn event<T: Serialize>(
    db: &Connection,
    work: &str,
    actor: &str,
    target: &str,
    kind: &str,
    value: &T,
    invocation: Option<&str>,
) -> Result<i64> {
    let digest = put(db, value)?;
    db.execute("INSERT INTO events(work,actor,target,kind,digest,invocation,created) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![work,actor,target,kind,digest,invocation,now()])?;
    Ok(db.last_insert_rowid())
}
pub fn events(db: &Connection, work: &str, actor: &str, after: i64) -> Result<Vec<Value>> {
    let mut statement = db.prepare(
        "SELECT e.seq,e.actor,e.target,e.kind,e.digest,e.invocation,e.created
         FROM events e
         WHERE e.work=?1 AND e.seq>?2 AND
           (e.target=?3 OR
             ((e.target='*' OR
               (e.kind='user_message' AND e.invocation IS NULL AND
                 EXISTS(SELECT 1 FROM objects o WHERE o.digest=e.digest
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND json_extract(CAST(o.bytes AS TEXT),'$.human_request') IS NULL)))
              AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?3 AND j.kind='invitation' AND j.seq<=e.seq)))
         ORDER BY e.seq",
    )?;
    let rows = statement
        .query_map(params![work, after, actor], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    rows.into_iter().map(|(seq,actor,target,kind,digest,invocation,created)| Ok(json!({"event":seq,"experience":format!("experience:event-{seq}@1"),"actor":actor,"target":target,"kind":kind,"body":object::<Value>(db,&digest)?,"digest":digest,"invocation":invocation,"created":created}))).collect()
}

/// One witness to a chosen wait condition, not the cause of a dispatch or a receipt for reading it.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitSignal {
    Inbox { event: i64 },
    OutsideStep { reference: String },
    PeerPublication { event: i64 },
    PeerChoice { reference: String },
}

const HIGH_PRIORITY_WAIT_EVENTS: &[&str] = &[
    "requirements_amended",
    "user_message",
    "user_acceptance",
    "explicit_resume",
    "room_quiescent_wake",
];

/// Both the scheduler and the local inspector use this read. Do not consume an
/// event, lift a hold, or include a deadline in the arrival check.
pub fn wait_signal(db: &Connection, part: &super::protocol::Participation) -> Result<Option<WaitSignal>> {
    let super::protocol::Continuation::Wait { on_events, on_peer_settled, on_peer_publication, .. } = &part.continuation else { return Ok(None) };
    // Only a completely unfiltered wait defaults to any inbox arrival.
    let check_inbox = !on_events.is_empty() || (on_peer_settled.is_empty() && on_peer_publication.is_empty());
    if check_inbox {
        if let Some(event) = matching_event(db, &part.work, &part.persona, part.cursor, on_events)? {
            return Ok(Some(WaitSignal::Inbox { event }));
        }
    }
    // Always honor high-priority operator/user/quiescence wakes even when waiting
    // on narrow event filters, peer settlement, or peer publication.
    if !check_inbox || !on_events.is_empty() {
        if let Some(event) = matching_event(db, &part.work, &part.persona, part.cursor, HIGH_PRIORITY_WAIT_EVENTS)? {
            return Ok(Some(WaitSignal::Inbox { event }));
        }
        // A direct peer knock addressed specifically to this waiting persona always wakes
        // a voluntary Wait (never Continuation::Stop, which already returned Ok(None) above).
        // Broadcast target='*' remains governed by on_events.
        if let Some(event) = direct_peer_knock(db, &part.work, &part.persona, part.cursor)? {
            return Ok(Some(WaitSignal::Inbox { event }));
        }
    }
    if let Some(reference) = super::human_requests::following::new_edition(db, part)? {
        return Ok(Some(WaitSignal::OutsideStep { reference }));
    }
    if let Some(event) = super::peer_wait::publication_event(db, part, on_peer_publication)? {
        return Ok(Some(WaitSignal::PeerPublication { event }));
    }
    if let Some(reference) = super::peer_wait::publication_peer_stopped_ref(db, part)? {
        return Ok(Some(WaitSignal::PeerChoice { reference }));
    }
    match super::peer_wait::changes(db, part)?.first() {
        Some(choice) => {
            let reference = choice["choice_edition"].as_str().ok_or_else(|| failure("Missing peer choice edition"))?;
            Ok(Some(WaitSignal::PeerChoice { reference: reference.into() }))
        }
        None => Ok(None),
    }
}

pub fn waiting_arrival(db: &Connection, part: &super::protocol::Participation) -> Result<bool> {
    Ok(wait_signal(db, part)?.is_some())
}

pub fn has_arrival(db:&Connection, work:&str, actor:&str, after:i64, kinds:&[String])->Result<bool> {
    Ok(matching_event(db, work, actor, after, kinds)?.is_some())
}

fn direct_peer_knock(db: &Connection, work: &str, actor: &str, after: i64) -> Result<Option<i64>> {
    let event: Option<i64> = db
        .query_row(
            "SELECT seq FROM events
             WHERE work = ?1
               AND target = ?2
               AND seq > ?3
               AND actor != ?2
               AND kind IN ('message', 'handoff_offered', 'contribution_proposal', 'agreement_proposed')
             ORDER BY seq
             LIMIT 1",
            params![work, actor, after],
            |r| r.get(0),
        )
        .optional()?;
    Ok(event)
}

fn matching_event<S: AsRef<str>>(db:&Connection, work:&str, actor:&str, after:i64, kinds:&[S])->Result<Option<i64>> {
    let specific = kinds.iter().any(|k| k.as_ref().starts_with("human_request:"));
    let part_id = format!("{work}/{actor}");
    let current_part_invocation: Option<String> = db
        .query_row(
            "SELECT v.invocation FROM versions v JOIN invocations i ON i.id = v.invocation
             WHERE v.kind = 'participation' AND v.id = ?1 AND i.work = ?2 AND i.actor = ?3 AND i.state = 'accepted'
             ORDER BY v.revision DESC LIMIT 1",
            params![part_id, work, actor],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    // Keep the eligibility scan lazy. Sorting all candidates could evaluate
    // an unrelated malformed report after we already have a matching event.
    let mut query = db.prepare(
        "SELECT e.kind, e.actor, e.target, e.invocation,
        CASE WHEN e.kind='tool_result' AND e.invocation IS NOT NULL AND e.actor=?3
        THEN EXISTS(SELECT 1 FROM outbox o WHERE o.invocation=e.invocation AND o.state IN ('completed','superseded')
            AND o.id=(SELECT json_extract(CAST(bytes AS TEXT),'$.effect') FROM objects WHERE digest=e.digest))
        ELSE 0 END,
        CASE WHEN ?4 AND e.invocation IS NULL AND e.target=?3 AND e.kind IN ('user_message','human_request_progress')
        THEN (SELECT json_extract(CAST(bytes AS TEXT),'$.human_request') FROM objects WHERE digest=e.digest) END, e.seq
        FROM events e WHERE e.work=?1 AND e.seq>?2 AND
        (e.target=?3 OR
          ((e.target='*' OR
            (e.kind='user_message' AND e.invocation IS NULL AND
              EXISTS(SELECT 1 FROM objects o WHERE o.digest=e.digest
                AND json_valid(CAST(o.bytes AS TEXT))
                AND json_extract(CAST(o.bytes AS TEXT),'$.human_request') IS NULL)))
           AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?3 AND j.kind='invitation' AND j.seq<=e.seq)))",
    )?;
    let mut rows=query.query(params![work,after,actor,specific])?;
    while let Some(row)=rows.next()? {
        let kind: String = row.get(0)?;
        let event_actor: String = row.get(1)?;
        let target: String = row.get(2)?;
        let event_invocation: Option<String> = row.get(3)?;
        let async_outbox_result: bool = row.get(4)?;
        // Prevent internal ops from the decision that chose Wait from immediately
        // self-waking, while still waking on asynchronous outbox completions and external events.
        if current_part_invocation.is_some()
            && event_invocation == current_part_invocation
            && event_actor == actor
            && !(kind == "tool_result" && async_outbox_result)
        {
            continue;
        }
        let report: Option<String> = row.get(5)?;
        if report.is_some_and(|handle| kinds.iter().any(|k| super::human_requests::newer_report(k.as_ref(), &handle))) {
            return Ok(Some(row.get(6)?));
        }
        // Recording one's own next-context selection introduces no new observation.
        let status = matches!(kind.as_str(),"request_joined"|"request_declined"|"request_left");
        let returned = matches!(kind.as_str(), "request_reply" | "request_delivery" | "request_declined" | "request_left");
        let target_matches_peer = target == actor
            || (target == "*"
                && matches!(
                    kind.as_str(),
                    "message" | "handoff_resolved" | "agreement_proposed" | "agreement_response"
                ));
        let incoming_peer_message = event_actor != actor
            && target_matches_peer
            && matches!(
                kind.as_str(),
                "message"
                    | "reply"
                    | "handoff_offered"
                    | "handoff_resolved"
                    | "contribution_proposal"
                    | "agreement_proposed"
                    | "agreement_response"
                    | "asset_feedback"
                    | "request_reply"
                    | "request_delivery"
                    | "requester_message"
                    | "requester_review"
                    | "request_declined"
                    | "request_left"
            );
        let runtime_bookkeeping = matches!(
            kind.as_str(),
            "appraisal_selected"
                | "decision_rejected"
                | "control_changed"
                | "inference_recovery_scheduled"
                | "provider_failure"
                | "context_recovery_scheduled"
                | "output_recovery_scheduled"
                | "character_input_unverified"
                | "recovered_invocation"
                | "runner_failure"
                | "activity_execution_ended"
                | "uncertain_effect"
        );
        if (kinds.is_empty() && !runtime_bookkeeping) || kinds.iter().any(|requested| {
            let requested = requested.as_ref();
            requested == kind.as_str()
                || (requested == "peer_message" && incoming_peer_message)
                || (requested == "result_review" && kind == "package_review")
                || (matches!(requested, "delivery" | "result_delivery") && matches!(kind.as_str(), "delivery" | "request_delivery"))
                || (requested == "request_status" && status)
                || (requested == "request_return" && returned)
        }) {
            return Ok(Some(row.get(6)?));
        }
    }
    Ok(None)
}
pub fn stopped(db: &Connection, work: &str, actor: &str) -> Result<Option<Value>> {
    let ended: Option<(i64, String)> = db.query_row(
        "SELECT h.revision,json_extract(CAST(o.bytes AS TEXT),'$.last_dissolution')
         FROM heads h JOIN objects o ON o.digest=h.digest WHERE h.kind='work' AND h.id=?1
         AND json_extract(CAST(o.bytes AS TEXT),'$.phase')='dissolved'",
        [work], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    if let Some((revision, dissolution)) = ended {
        return Ok(Some(json!({"scope":format!("work:{work}"),"state":"dissolved","revision":revision,"dissolution":dissolution})));
    }
    for scope in [
        "global".to_string(),
        format!("work:{work}"),
        format!("persona:{actor}"),
    ] {
        let row: Option<(String, i64, String)> = db
            .query_row(
                "SELECT state,revision,reason FROM controls WHERE scope=?1",
                [&scope],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((state, revision, reason)) = row {
            if state != "running" {
                return Ok(Some(
                    json!({"scope":scope,"state":state,"revision":revision,"reason":reason}),
                ));
            }
        }
    }
    Ok(None)
}

pub fn control_versions(db: &Connection, work: &str, actor: &str) -> Result<Value> {
    let mut revisions = serde_json::Map::new();
    for scope in [
        "global".to_string(),
        format!("work:{work}"),
        format!("persona:{actor}"),
    ] {
        let revision: Option<i64> = db
            .query_row(
                "SELECT revision FROM controls WHERE scope=?1",
                [&scope],
                |r| r.get(0),
            )
            .optional()?;
        revisions.insert(scope, json!(revision.unwrap_or(0)));
    }
    Ok(Value::Object(revisions))
}


/// Historical job records remain available when inspecting an existing workspace.
pub fn job_index(db: &Connection, unfinished_only: bool) -> Result<Vec<Value>> {
    Ok(list(db, "job")?.into_iter().filter(|record| {
        !unfinished_only || matches!(record.body["state"].as_str(), Some("running" | "submitted" | "uncertain"))
    }).map(|record| {
        let mut body = record.body;
        body["reference"] = json!(record.reference.handle());
        body
    }).collect())
}

/// True when an outgoing nonblank `reply` or `message` addressed to `"user"`
/// (optionally filtered to one `actor`) exists in `work` at a `seq` strictly
/// greater than the latest incoming operator event (`user_message`,
/// `requirements_amended`, `user_acceptance`, or `explicit_resume`).
pub fn has_unanswered_user_communication(
    db: &Connection,
    work: &str,
    actor: Option<&str>,
) -> Result<bool> {
    let last_outgoing_seq: Option<i64> = match actor {
        Some(actor) => db.query_row(
            "SELECT MAX(e.seq) FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.work = ?1
               AND e.actor = ?2
               AND e.target = 'user'
               AND e.kind IN ('reply', 'message')
               AND json_valid(CAST(o.bytes AS TEXT))
               AND length(trim(COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.text'), ''))) > 0",
            params![work, actor],
            |r| r.get(0),
        )?,
        None => db.query_row(
            "SELECT MAX(e.seq) FROM events e
             JOIN objects o ON o.digest = e.digest
             WHERE e.work = ?1
               AND e.target = 'user'
               AND e.kind IN ('reply', 'message')
               AND json_valid(CAST(o.bytes AS TEXT))
               AND length(trim(COALESCE(json_extract(CAST(o.bytes AS TEXT), '$.text'), ''))) > 0",
            [work],
            |r| r.get(0),
        )?,
    };
    let Some(outgoing_seq) = last_outgoing_seq else {
        return Ok(false);
    };
    let last_incoming_seq: i64 = match actor {
        Some(actor) => db.query_row(
            "SELECT COALESCE(MAX(e.seq), 0) FROM events e
             WHERE e.work = ?1
               AND (
                 (e.target IN (?2, '*')
                   AND e.kind IN ('user_message', 'requirements_amended', 'user_acceptance', 'explicit_resume'))
                 OR (
                   e.kind = 'user_message'
                   AND e.invocation IS NULL
                   AND EXISTS(
                     SELECT 1 FROM objects o
                     WHERE o.digest = e.digest
                       AND json_valid(CAST(o.bytes AS TEXT))
                       AND json_extract(CAST(o.bytes AS TEXT), '$.human_request') IS NULL
                   )
                   AND EXISTS(
                     SELECT 1 FROM events j
                     WHERE j.work = e.work AND j.target = ?2 AND j.kind = 'invitation' AND j.seq <= e.seq
                   )
                 )
               )",
            params![work, actor],
            |r| r.get(0),
        )?,
        None => db.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events
             WHERE work = ?1
               AND kind IN ('user_message', 'requirements_amended', 'user_acceptance', 'explicit_resume')",
            [work],
            |r| r.get(0),
        )?,
    };
    Ok(outgoing_seq > last_incoming_seq)
}
