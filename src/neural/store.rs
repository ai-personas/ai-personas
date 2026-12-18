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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct VerifiedSchemaKey {
    path: PathBuf,
    ino: u64,
}

fn verified_schema_key(db_path: &Path) -> Option<VerifiedSchemaKey> {
    let meta = std::fs::metadata(db_path).ok()?;
    let path = db_path
        .canonicalize()
        .unwrap_or_else(|_| db_path.to_path_buf());
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    #[cfg(not(unix))]
    let ino = 0u64;
    Some(VerifiedSchemaKey { path, ino })
}

static VERIFIED_STORE_SCHEMAS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<VerifiedSchemaKey>>,
> = std::sync::OnceLock::new();

/// Evict any cached schema verification entries for `path` (accepting either a
/// workspace root directory or a direct `neural.sqlite` path) so external
/// replacements such as `archive::restore` always re-verify and re-migrate.
pub fn invalidate_verified_schema(path: &Path) {
    let Some(cache) = VERIFIED_STORE_SCHEMAS.get() else {
        return;
    };
    let mut targets = Vec::with_capacity(5);
    targets.push(path.to_path_buf());
    let db_child = path.join("neural.sqlite");
    if let Ok(canon_child) = db_child.canonicalize() {
        targets.push(canon_child);
    }
    targets.push(db_child);
    if let Ok(canon) = path.canonicalize() {
        targets.push(canon.clone());
        targets.push(canon.join("neural.sqlite"));
    }
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|k| !targets.iter().any(|t| t == &k.path));
}

struct SchemaMigrationState {
    indexed: i64,
    required_tables: i64,
    required_new_indexes: i64,
    has_redundant_indexes: bool,
    has_source_event_id: bool,
    has_source_dedup_index: bool,
    workspace_file_pending_cols: i64,
}

impl SchemaMigrationState {
    fn check(db: &Connection) -> Result<Self> {
        let indexed: i64 = db.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN (
                'invocation_actor_state',
                'event_invocation_kind',
                'invocation_state_updated',
                'version_kind_invocation',
                'events_kind_seq',
                'invocations_updated',
                'invocations_actor_updated',
                'versions_kind_created',
                'events_work_actor_kind_seq',
                'events_work_kind_seq',
                'events_digest',
                'versions_invocation_kind',
                'versions_digest',
                'outbox_actor_state_work',
                'outbox_work_state',
                'invocations_snapshot',
                'invocations_response',
                'invocations_receipt'
            )",
            [],
            |r| r.get(0),
        )?;
        let required_tables: i64 = db.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN (
                'provider_outputs',
                'workspace_files',
                'web_cache',
                'object_provenance',
                'deletion_tombstone'
            )",
            [],
            |r| r.get(0),
        )?;
        let required_new_indexes: i64 = db.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN (
                'idx_workspace_files_work',
                'idx_workspace_files_outbox',
                'idx_web_cache_stored_at'
            )",
            [],
            |r| r.get(0),
        )?;
        let has_redundant_indexes: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name IN (
                'outbox_invocation',
                'idx_object_provenance_digest'
            ))",
            [],
            |r| r.get(0),
        )?;
        let has_source_event_id: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name = 'source_event_id')",
            [],
            |r| r.get(0),
        )?;
        let has_source_dedup_index: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='events_source_dedup')",
            [],
            |r| r.get(0),
        )?;
        let workspace_file_pending_cols: i64 = db.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('workspace_files') WHERE name IN (
                'pending_author',
                'pending_work',
                'pending_invocation',
                'pending_operation'
            )",
            [],
            |r| r.get(0),
        )?;
        Ok(Self {
            indexed,
            required_tables,
            required_new_indexes,
            has_redundant_indexes,
            has_source_event_id,
            has_source_dedup_index,
            workspace_file_pending_cols,
        })
    }

    fn needs_migration(&self) -> bool {
        self.indexed < 18
            || self.required_tables < 5
            || self.required_new_indexes < 3
            || self.has_redundant_indexes
            || !self.has_source_event_id
            || !self.has_source_dedup_index
            || self.workspace_file_pending_cols < 4
    }
}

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
            CREATE INDEX versions_invocation_kind ON versions(invocation,kind);
            CREATE INDEX versions_digest ON versions(digest);
            CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT,work TEXT NOT NULL,actor TEXT NOT NULL,target TEXT NOT NULL,kind TEXT NOT NULL,digest TEXT NOT NULL REFERENCES objects(digest),invocation TEXT,created INTEGER NOT NULL,source_event_id TEXT);
            CREATE INDEX event_delivery ON events(work,target,seq);
            CREATE INDEX event_invocation_kind ON events(invocation,kind);
            CREATE INDEX events_kind_seq ON events(kind,seq);
            CREATE INDEX events_work_actor_kind_seq ON events(work,actor,kind,seq);
            CREATE INDEX events_work_kind_seq ON events(work,kind,seq);
            CREATE INDEX events_digest ON events(digest);
            CREATE UNIQUE INDEX events_source_dedup ON events(work,kind,source_event_id) WHERE source_event_id IS NOT NULL;
            CREATE TABLE invocations(id TEXT PRIMARY KEY,work TEXT NOT NULL,actor TEXT NOT NULL,state TEXT NOT NULL,snapshot TEXT NOT NULL REFERENCES objects(digest),response TEXT REFERENCES objects(digest),receipt TEXT REFERENCES objects(digest),created INTEGER NOT NULL,updated INTEGER NOT NULL);
            CREATE UNIQUE INDEX one_decision_authority ON invocations(actor) WHERE state IN ('prepared','dispatched','responded');
            CREATE INDEX invocation_work ON invocations(work,created);
            CREATE INDEX invocation_actor_state ON invocations(actor,state,updated);
            CREATE INDEX invocation_state_updated ON invocations(state,updated);
            CREATE INDEX invocations_updated ON invocations(updated);
            CREATE INDEX invocations_actor_updated ON invocations(actor,updated DESC);
            CREATE INDEX invocations_snapshot ON invocations(snapshot);
            CREATE INDEX invocations_response ON invocations(response);
            CREATE INDEX invocations_receipt ON invocations(receipt);
            CREATE TABLE outbox(id TEXT PRIMARY KEY,invocation TEXT NOT NULL REFERENCES invocations(id),ordinal INTEGER NOT NULL,work TEXT NOT NULL,actor TEXT NOT NULL,operation TEXT NOT NULL REFERENCES objects(digest),state TEXT NOT NULL,result TEXT REFERENCES objects(digest),UNIQUE(invocation,ordinal));
            CREATE INDEX pending_outbox ON outbox(state,invocation,ordinal);
            CREATE INDEX outbox_actor_state_work ON outbox(actor,state,work);
            CREATE INDEX outbox_work_state ON outbox(work,state);
            CREATE TABLE controls(scope TEXT PRIMARY KEY,state TEXT NOT NULL,revision INTEGER NOT NULL,reason TEXT NOT NULL,updated INTEGER NOT NULL);
            CREATE TABLE asset_index(id TEXT PRIMARY KEY,path TEXT NOT NULL,owner TEXT NOT NULL,cues TEXT NOT NULL);
            CREATE INDEX asset_paths ON asset_index(path);
            CREATE TABLE provider_outputs(receipt TEXT PRIMARY KEY REFERENCES objects(digest),digest TEXT NOT NULL,bytes BLOB NOT NULL);
            CREATE TABLE workspace_files(path TEXT PRIMARY KEY,sha256 TEXT NOT NULL,bytes INTEGER NOT NULL,author TEXT NOT NULL,work TEXT NOT NULL,invocation TEXT NOT NULL,operation TEXT NOT NULL,outbox_id TEXT,updated INTEGER NOT NULL,pending_author TEXT,pending_work TEXT,pending_invocation TEXT,pending_operation TEXT);
            CREATE INDEX idx_workspace_files_work ON workspace_files(work,updated DESC);
            CREATE INDEX idx_workspace_files_outbox ON workspace_files(outbox_id) WHERE outbox_id IS NOT NULL;
            CREATE TABLE web_cache(work TEXT NOT NULL,kind TEXT NOT NULL,cache_key TEXT NOT NULL,receipt_digest TEXT NOT NULL,actor TEXT NOT NULL,stored_at INTEGER NOT NULL,PRIMARY KEY(work,kind,cache_key));
            CREATE INDEX idx_web_cache_stored_at ON web_cache(work,kind,stored_at DESC);
            CREATE TABLE object_provenance(digest TEXT NOT NULL,work TEXT NOT NULL,actor TEXT NOT NULL,kind TEXT NOT NULL,tool TEXT,visibility TEXT NOT NULL,source_event_seq INTEGER NOT NULL,PRIMARY KEY(digest,source_event_seq));
            CREATE TABLE deletion_tombstone(digest TEXT PRIMARY KEY,reason TEXT NOT NULL,actor TEXT NOT NULL,deleted_at INTEGER NOT NULL);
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
        invalidate_verified_schema(&db_path);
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
            "PRAGMA trusted_schema = OFF; PRAGMA journal_size_limit = 67108864; PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -32768; PRAGMA mmap_size = 268435456;",
        )?;
        let initial_key = verified_schema_key(&db_path);
        let schema_verified = initial_key.as_ref().is_some_and(|key| {
            let cache = VERIFIED_STORE_SCHEMAS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.contains(key)
        });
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
            if SchemaMigrationState::check(&db)?.needs_migration() {
                let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let state = SchemaMigrationState::check(&tx)?;
                if state.needs_migration() {
                    if state.required_tables < 5 || state.required_new_indexes < 3 {
                        tx.execute_batch(
                            "CREATE TABLE IF NOT EXISTS provider_outputs(
                                receipt TEXT PRIMARY KEY REFERENCES objects(digest),
                                digest TEXT NOT NULL,
                                bytes BLOB NOT NULL
                            );
                            CREATE TABLE IF NOT EXISTS workspace_files(
                                path TEXT PRIMARY KEY,
                                sha256 TEXT NOT NULL,
                                bytes INTEGER NOT NULL,
                                author TEXT NOT NULL,
                                work TEXT NOT NULL,
                                invocation TEXT NOT NULL,
                                operation TEXT NOT NULL,
                                outbox_id TEXT,
                                updated INTEGER NOT NULL,
                                pending_author TEXT,
                                pending_work TEXT,
                                pending_invocation TEXT,
                                pending_operation TEXT
                            );
                            CREATE INDEX IF NOT EXISTS idx_workspace_files_work ON workspace_files(work, updated DESC);
                            CREATE INDEX IF NOT EXISTS idx_workspace_files_outbox ON workspace_files(outbox_id) WHERE outbox_id IS NOT NULL;
                            CREATE TABLE IF NOT EXISTS web_cache(
                                work TEXT NOT NULL,
                                kind TEXT NOT NULL,
                                cache_key TEXT NOT NULL,
                                receipt_digest TEXT NOT NULL,
                                actor TEXT NOT NULL,
                                stored_at INTEGER NOT NULL,
                                PRIMARY KEY(work, kind, cache_key)
                            );
                            CREATE INDEX IF NOT EXISTS idx_web_cache_stored_at ON web_cache(work, kind, stored_at DESC);
                            CREATE TABLE IF NOT EXISTS object_provenance(
                                digest TEXT NOT NULL,
                                work TEXT NOT NULL,
                                actor TEXT NOT NULL,
                                kind TEXT NOT NULL,
                                tool TEXT,
                                visibility TEXT NOT NULL,
                                source_event_seq INTEGER NOT NULL,
                                PRIMARY KEY(digest, source_event_seq)
                            );
                            CREATE TABLE IF NOT EXISTS deletion_tombstone(
                                digest TEXT PRIMARY KEY,
                                reason TEXT NOT NULL,
                                actor TEXT NOT NULL,
                                deleted_at INTEGER NOT NULL
                            );",
                        )?;
                    }
                    if !state.has_source_event_id {
                        tx.execute_batch("ALTER TABLE events ADD COLUMN source_event_id TEXT;")?;
                    }
                    if state.workspace_file_pending_cols < 4 {
                        for col in [
                            "pending_author",
                            "pending_work",
                            "pending_invocation",
                            "pending_operation",
                        ] {
                            let has_col: bool = tx.query_row(
                                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('workspace_files') WHERE name = ?1)",
                                [col],
                                |r| r.get(0),
                            )?;
                            if !has_col {
                                tx.execute_batch(&format!(
                                    "ALTER TABLE workspace_files ADD COLUMN {col} TEXT;"
                                ))?;
                            }
                        }
                    }
                    if state.indexed < 18 {
                        tx.execute_batch(
                            "CREATE INDEX IF NOT EXISTS invocation_actor_state ON invocations(actor,state,updated);
                             CREATE INDEX IF NOT EXISTS event_invocation_kind ON events(invocation,kind);
                             CREATE INDEX IF NOT EXISTS invocation_state_updated ON invocations(state,updated);
                             CREATE INDEX IF NOT EXISTS version_kind_invocation ON versions(kind,invocation);
                             CREATE INDEX IF NOT EXISTS events_kind_seq ON events(kind, seq);
                             CREATE INDEX IF NOT EXISTS invocations_updated ON invocations(updated);
                             CREATE INDEX IF NOT EXISTS invocations_actor_updated ON invocations(actor, updated DESC);
                             CREATE INDEX IF NOT EXISTS versions_kind_created ON versions(kind, created DESC);
                             CREATE INDEX IF NOT EXISTS events_work_actor_kind_seq ON events(work, actor, kind, seq);
                             CREATE INDEX IF NOT EXISTS events_work_kind_seq ON events(work, kind, seq);
                             CREATE INDEX IF NOT EXISTS events_digest ON events(digest);
                             CREATE INDEX IF NOT EXISTS versions_invocation_kind ON versions(invocation, kind);
                             CREATE INDEX IF NOT EXISTS versions_digest ON versions(digest);
                             CREATE INDEX IF NOT EXISTS outbox_actor_state_work ON outbox(actor, state, work);
                             CREATE INDEX IF NOT EXISTS outbox_work_state ON outbox(work, state);
                             CREATE INDEX IF NOT EXISTS invocations_snapshot ON invocations(snapshot);
                             CREATE INDEX IF NOT EXISTS invocations_response ON invocations(response);
                             CREATE INDEX IF NOT EXISTS invocations_receipt ON invocations(receipt);",
                        )?;
                    }
                    if !state.has_source_dedup_index {
                        tx.execute_batch(
                            "CREATE UNIQUE INDEX IF NOT EXISTS events_source_dedup ON events(work, kind, source_event_id) WHERE source_event_id IS NOT NULL;",
                        )?;
                    }
                    if state.has_redundant_indexes {
                        tx.execute_batch(
                            "DROP INDEX IF EXISTS outbox_invocation;
                             DROP INDEX IF EXISTS idx_object_provenance_digest;",
                        )?;
                    }
                }
                tx.commit()?;
            }
            if let Some(final_key) = verified_schema_key(&db_path) {
                let cache = VERIFIED_STORE_SCHEMAS
                    .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
                let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                if guard.len() > 512 {
                    guard.clear();
                }
                guard.insert(final_key);
            }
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
    db.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA foreign_keys = ON; PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -16384; PRAGMA mmap_size = 268435456; BEGIN DEFERRED;")?;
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
        "adoptions":list(db,"adoption")?,
        "lane_c_reconciliations":list(db,"lane_c_reconciliation")?,
        "configuration_changes":list(db,"configuration_change")?,
        "deployment_manifest_command":"ai-personas manifest",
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
        CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT),'$.data.work.reference') END
        FROM heads h JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision
        JOIN objects b ON b.digest=h.digest JOIN invocations i ON i.id=v.invocation AND i.state='accepted'
        JOIN objects s ON s.digest=i.snapshot JOIN heads w ON w.kind='work' AND w.id=i.work
        WHERE h.kind='delivery' AND (?1 IS NULL OR i.work=?1)
        AND json_valid(CAST(b.bytes AS TEXT)) AND json_valid(CAST(s.bytes AS TEXT))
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
/// `package_review` records targeting that exact `delivery_ref` and pre-issue
/// `package_review:*` handles explicitly cited in `body["reviews"]` (which
/// passed `check_reliance` for that exact package). Voided older-edition
/// reviews in `body["evidence"]` are never counted as live reviews, and
/// self-reviews (`author == delivery.owner` or `reviewer_independent == false`)
/// are separated into `self_reviews` rather than counted toward `peer_reviews`.
pub fn delivery_package_reviews(
    db: &Connection,
) -> Result<std::collections::BTreeMap<String, Value>> {
    #[derive(Default)]
    struct VerdictCounts {
        total: u64,
        supported: u64,
        concern: u64,
        inconclusive: u64,
        self_reviews: u64,
    }

    fn is_independent_review(
        review_body: &Value,
        delivery_owner: Option<&str>,
    ) -> bool {
        if review_body["reviewer_independent"].as_bool() == Some(false) {
            return false;
        }
        let author = review_body["author"].as_str().filter(|s| !s.is_empty());
        let author_kind = review_body["author_kind"].as_str();
        if author_kind != Some("operator") {
            if let Some(a) = author {
                if delivery_owner.filter(|s| !s.is_empty()) == Some(a) {
                    return false;
                }
                if review_body["subject"]["members"]
                    .as_object()
                    .is_some_and(|m| m.values().any(|v| v["content_author"].as_str() == Some(a)))
                {
                    return false;
                }
            }
        }
        true
    }

    fn delivery_member_set(
        db: &Connection,
        delivery_body: &Value,
    ) -> Option<std::collections::BTreeSet<(String, String)>> {
        let artifacts = delivery_body["artifacts"].as_array()?;
        if artifacts.is_empty() {
            return None;
        }
        let mut set = std::collections::BTreeSet::new();
        for item in artifacts {
            let reference = item.as_str().filter(|s| !s.is_empty())?;
            let asset = exact(db, reference).ok()?;
            if asset.reference.kind != "asset" || asset.reference.handle() != reference {
                return None;
            }
            let blob = asset.body["blob"].as_str().filter(|s| !s.is_empty())?;
            set.insert((reference.to_owned(), format!("object:{blob}")));
        }
        Some(set)
    }

    fn review_member_set(
        review_body: &Value,
    ) -> Option<std::collections::BTreeSet<(String, String)>> {
        let members = review_body["subject"]["members"].as_object()?;
        if members.is_empty() {
            return None;
        }
        let mut set = std::collections::BTreeSet::new();
        for member in members.values() {
            let reference = member["reference"].as_str().filter(|s| !s.is_empty())?;
            let content = member["content"].as_str().filter(|s| !s.is_empty())?;
            set.insert((reference.to_owned(), content.to_owned()));
        }
        Some(set)
    }

    fn add_verdict(
        counts: &mut std::collections::BTreeMap<String, VerdictCounts>,
        seen: &mut std::collections::BTreeSet<(String, String)>,
        delivery: String,
        review_ref: String,
        verdict: Option<&str>,
        independent: bool,
    ) {
        if !seen.insert((delivery.clone(), review_ref)) {
            return;
        }
        let entry = counts.entry(delivery).or_default();
        if !independent {
            entry.self_reviews += 1;
            return;
        }
        entry.total += 1;
        match verdict {
            Some("supported") => entry.supported += 1,
            Some("concern") => entry.concern += 1,
            Some("inconclusive") => entry.inconclusive += 1,
            _ => {}
        }
    }

    let mut counts = std::collections::BTreeMap::<String, VerdictCounts>::new();
    let mut seen = std::collections::BTreeSet::<(String, String)>::new();

    // Load current head `delivery` records first so we know every delivery's owner
    // and relied-on `body["reviews"]`.
    let mut delivery_owners = std::collections::BTreeMap::<String, String>::new();
    let mut head_deliveries = Vec::<(String, Value)>::new();
    {
        let mut delivery_query = db.prepare(
            "SELECT h.id, h.revision, o.bytes
             FROM heads h
             JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision AND v.digest=h.digest
             JOIN objects o ON o.digest=h.digest
             WHERE h.kind='delivery'",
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
            if let Some(owner) = body["owner"].as_str().filter(|s| !s.is_empty()) {
                delivery_owners.insert(delivery_ref.clone(), owner.to_owned());
            }
            head_deliveries.push((delivery_ref, body));
        }
    }

    // Post-issue `package_review` heads whose `$.subject.delivery` targets an exact delivery.
    {
        let mut query = db.prepare(
            "SELECT h.id, h.revision, o.bytes
             FROM heads h
             JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision AND v.digest=h.digest
             JOIN objects o ON o.digest=h.digest
             WHERE h.kind='package_review'",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let review_id: String = row.get(0)?;
            let review_rev: i64 = row.get(1)?;
            let bytes: Vec<u8> = row.get(2)?;
            let Ok(review_body) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let Some(delivery) = review_body["subject"]["delivery"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            let owner_owned: Option<String> = match delivery_owners.get(&delivery) {
                Some(o) => Some(o.clone()),
                None => exact(db, &delivery)
                    .ok()
                    .and_then(|rec| rec.body["owner"].as_str().map(str::to_owned)),
            };
            let independent = is_independent_review(&review_body, owner_owned.as_deref());
            let review_ref = format!("package_review:{review_id}@{review_rev}");
            let verdict = review_body["verdict"].as_str();
            add_verdict(&mut counts, &mut seen, delivery, review_ref, verdict, independent);
        }
    }

    // Pre-issue `package_review:*` handles explicitly cited ONLY in `body["reviews"]`
    // (never `body["evidence"]`, which retains voided older-edition reviews).
    let mut cited_review_query = db.prepare(
        "SELECT o.bytes
         FROM versions v
         JOIN objects o ON o.digest=v.digest
         WHERE v.kind='package_review' AND v.id=?1 AND v.revision=?2",
    )?;
    for (delivery_ref, body) in head_deliveries {
        let delivery_owner = body["owner"].as_str();
        let mut expected_members: Option<Option<std::collections::BTreeSet<(String, String)>>> =
            None;
        let reviews_val = &body["reviews"];
        let cited_refs = reviews_val
            .as_str()
            .into_iter()
            .chain(
                reviews_val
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
            let Some(review_bytes) = cited_review_query
                .query_row(params![rev_id, rev_num], |r| r.get::<_, Vec<u8>>(0))
                .optional()?
            else {
                continue;
            };
            let Ok(review_body) = serde_json::from_slice::<Value>(&review_bytes) else {
                continue;
            };
            let Some(expected) = expected_members
                .get_or_insert_with(|| delivery_member_set(db, &body))
                .as_ref()
            else {
                continue;
            };
            if review_member_set(&review_body).as_ref() != Some(expected) {
                continue;
            }
            let independent = is_independent_review(&review_body, delivery_owner);
            let verdict = review_body["verdict"].as_str();
            add_verdict(&mut counts, &mut seen, key.0, key.1, verdict, independent);
        }
    }

    Ok(counts
        .into_iter()
        .map(|(delivery, c)| {
            let mut summary = json!({
                "total": c.total,
                "supported": c.supported,
                "concern": c.concern,
                "inconclusive": c.inconclusive,
            });
            if c.self_reviews > 0 {
                summary["self_reviews"] = json!(c.self_reviews);
            }
            (delivery, summary)
        })
        .collect())
}

const BLOB_CACHE_SHARDS: usize = 16;
const BLOB_SHARD_MAX_BYTES: usize = 4 * 1024 * 1024;

struct BlobNode {
    digest: String,
    data: std::sync::Arc<[u8]>,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Default)]
struct VerifiedBlobShard {
    index: std::collections::HashMap<String, usize>,
    nodes: Vec<Option<BlobNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    total_bytes: usize,
}

impl VerifiedBlobShard {
    fn unlink(&mut self, idx: usize) {
        let Some((prev, next)) = self.nodes[idx]
            .as_mut()
            .map(|node| (node.prev.take(), node.next.take()))
        else {
            return;
        };
        match prev {
            Some(p) => {
                if let Some(p_node) = self.nodes[p].as_mut() {
                    p_node.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(n) => {
                if let Some(n_node) = self.nodes[n].as_mut() {
                    n_node.prev = prev;
                }
            }
            None => self.tail = prev,
        }
    }

    fn push_tail(&mut self, idx: usize) {
        let old_tail = self.tail;
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = old_tail;
            node.next = None;
        }
        match old_tail {
            Some(t) => {
                if let Some(t_node) = self.nodes[t].as_mut() {
                    t_node.next = Some(idx);
                }
            }
            None => self.head = Some(idx),
        }
        self.tail = Some(idx);
    }

    fn move_to_tail(&mut self, idx: usize) {
        if self.tail == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_tail(idx);
    }

    fn pop_head(&mut self) -> Option<BlobNode> {
        let idx = self.head?;
        self.unlink(idx);
        let node = self.nodes[idx].take()?;
        self.free.push(idx);
        self.index.remove(&node.digest);
        self.total_bytes = self.total_bytes.saturating_sub(node.data.len());
        Some(node)
    }

    fn get(&mut self, digest: &str) -> Option<std::sync::Arc<[u8]>> {
        let idx = *self.index.get(digest)?;
        self.move_to_tail(idx);
        self.nodes[idx]
            .as_ref()
            .map(|node| std::sync::Arc::clone(&node.data))
    }

    fn insert(&mut self, digest: String, data: std::sync::Arc<[u8]>) {
        if data.len() > BLOB_SHARD_MAX_BYTES {
            return;
        }
        if let Some(&idx) = self.index.get(&digest) {
            self.move_to_tail(idx);
            return;
        }
        while self.total_bytes.saturating_add(data.len()) > BLOB_SHARD_MAX_BYTES {
            if self.pop_head().is_none() {
                break;
            }
        }
        let len = data.len();
        let node = BlobNode {
            digest: digest.clone(),
            data,
            prev: None,
            next: None,
        };
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        };
        self.index.insert(digest, idx);
        self.push_tail(idx);
        self.total_bytes += len;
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
                let mut nested_removals: Vec<(String, String)> = Vec::new();
                if let Some(data_map) = root.get("data").and_then(Value::as_object) {
                    for (k, v) in data_map {
                        // Allowlist only large, repeated snapshot.data fields (and nested 4-tray
                        // sub-objects) that are never scanned by SQL `json_extract`/`json_each`
                        // queries, keeping inline stubs for every queried SQL path.
                        match k.as_str() {
                            "tray_3_chosen_pages" => {
                                if let Some(tray_map) = v.as_object() {
                                    for sub_key in ["available_tools", "available_tool_names"] {
                                        if let Some(sub_val) = tray_map.get(sub_key) {
                                            let field_bytes = serde_json::to_vec(sub_val)?;
                                            if field_bytes.len() < 256 {
                                                continue;
                                            }
                                            let ref_digest = put_bytes(
                                                db,
                                                "application/vnd.ap.snap-field+json",
                                                &field_bytes,
                                            )?;
                                            data_refs.insert(
                                                format!("{k}.{sub_key}"),
                                                Value::String(ref_digest),
                                            );
                                            nested_removals.push((k.clone(), sub_key.to_owned()));
                                        }
                                    }
                                }
                                continue;
                            }
                            "tray_2_commission" => {
                                if let Some(tray_map) = v.as_object() {
                                    for sub_key in [
                                        "peers",
                                        "outcomes",
                                        "deliveries",
                                        "agreements",
                                        "pre_delivery_package_reviews",
                                        "development",
                                        "your_relationship_notes",
                                        "user_messages",
                                        "open_human_requests",
                                        "outside_steps",
                                    ] {
                                        if let Some(sub_val) = tray_map.get(sub_key) {
                                            let field_bytes = serde_json::to_vec(sub_val)?;
                                            if field_bytes.len() < 256 {
                                                continue;
                                            }
                                            let ref_digest = put_bytes(
                                                db,
                                                "application/vnd.ap.snap-field+json",
                                                &field_bytes,
                                            )?;
                                            data_refs.insert(
                                                format!("{k}.{sub_key}"),
                                                Value::String(ref_digest),
                                            );
                                            nested_removals.push((k.clone(), sub_key.to_owned()));
                                        }
                                    }
                                }
                                continue;
                            }
                            _ => {}
                        }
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
                        for (parent, child) in nested_removals {
                            if let Some(tray_map) =
                                data_map.get_mut(&parent).and_then(Value::as_object_mut)
                            {
                                tray_map.remove(&child);
                            }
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
                        if let Some((parent, child)) = k.split_once('.') {
                            if let Some(parent_map) = data_map
                                .entry(parent.to_owned())
                                .or_insert_with(|| Value::Object(serde_json::Map::new()))
                                .as_object_mut()
                            {
                                parent_map.insert(child.to_owned(), field_val);
                            }
                        } else {
                            data_map.insert(k, field_val);
                        }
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
        WHERE h.kind=?1 AND json_valid(CAST(o.bytes AS TEXT)) AND json_extract(CAST(o.bytes AS TEXT),'$.work')=?2 ORDER BY h.id")?;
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
    let current_revision: i64 = {
        let mut stmt = db.prepare_cached("SELECT revision FROM heads WHERE kind=?1 AND id=?2")?;
        stmt.query_row(params![kind, id], |r| r.get(0))
            .optional()?
            .unwrap_or(0)
    };
    if current_revision != expected {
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

/// Insert an event idempotently keyed by `(work, kind, source_event_id)`.
/// Returns the existing `seq` when the exact payload digest and envelope match;
/// returns an explicit conflict error if the same `source_event_id` is retried
/// with altered bytes, actor, or target.
pub fn event_idempotent<T: Serialize>(
    db: &Connection,
    work: &str,
    actor: &str,
    target: &str,
    kind: &str,
    value: &T,
    invocation: Option<&str>,
    source_event_id: Option<&str>,
) -> Result<i64> {
    let Some(source_id) = source_event_id else {
        return event(db, work, actor, target, kind, value, invocation);
    };
    let source_id = source_id.trim();
    if source_id.is_empty() {
        return Err(failure("source_event_id must be non-empty when supplied"));
    }
    let raw = serde_json::to_vec(value)?;
    let candidate_digest = crate::store::sha256_bytes(&raw);
    let existing: Option<(i64, String, String, String)> = db
        .query_row(
            "SELECT seq, digest, actor, target
             FROM events
             WHERE work = ?1 AND kind = ?2 AND source_event_id = ?3",
            params![work, kind, source_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    if let Some((existing_seq, existing_digest, existing_actor, existing_target)) = existing {
        if existing_digest == candidate_digest
            && existing_actor == actor
            && existing_target == target
        {
            return Ok(existing_seq);
        }
        return Err(failure(format!(
            "Idempotency conflict for event ({work}, {kind}, source_event_id={source_id:?}): existing event seq {existing_seq} differs (existing digest={existing_digest}, incoming digest={candidate_digest})"
        )));
    }
    let digest = put(db, value)?;
    db.execute(
        "INSERT INTO events(work,actor,target,kind,digest,invocation,created,source_event_id)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![work, actor, target, kind, digest, invocation, now(), source_id],
    )?;
    Ok(db.last_insert_rowid())
}

/// Record an explicit deletion tombstone for a content-addressed object digest so
/// readers cleanly distinguish intentional deletion from accidental source loss.
pub fn record_deletion_tombstone(
    db: &Connection,
    digest: &str,
    reason: &str,
    actor: &str,
) -> Result<()> {
    let digest = digest.strip_prefix("object:").unwrap_or(digest).trim();
    if digest.is_empty() {
        return Err(failure("Deletion tombstone requires a non-empty digest"));
    }
    if reason.trim().is_empty() || actor.trim().is_empty() {
        return Err(failure("Deletion tombstone requires a nonblank reason and actor"));
    }
    db.execute(
        "INSERT INTO deletion_tombstone(digest, reason, actor, deleted_at)
         VALUES(?1, ?2, ?3, ?4)
         ON CONFLICT(digest) DO UPDATE SET
             reason = excluded.reason,
             actor = excluded.actor,
             deleted_at = excluded.deleted_at",
        params![digest, reason.trim(), actor.trim(), now()],
    )?;
    Ok(())
}

/// Return `true` iff `digest` has an explicit deletion tombstone recorded.
pub fn is_explicitly_deleted(db: &Connection, digest: &str) -> Result<bool> {
    let digest = digest.strip_prefix("object:").unwrap_or(digest).trim();
    if digest.is_empty() {
        return Ok(false);
    }
    if has_table(db, "deletion_tombstone")? {
        let mut stmt = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM deletion_tombstone WHERE digest = ?1)",
        )?;
        if stmt.query_row([digest], |r| r.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    let mut rec_stmt = db.prepare_cached(
        "SELECT EXISTS(
             SELECT 1 FROM heads
             WHERE kind IN ('explicit_deletion', 'deletion_tombstone') AND id = ?1
         )",
    )?;
    Ok(rec_stmt.query_row([digest], |r| r.get::<_, bool>(0))?)
}
/// Return the sequence number of `actor`'s active acceptance in `work`, if and
/// only if `actor` has accepted an invitation in the current participation cycle
/// without subsequently declining, leaving, or having the activity dissolved / re-invited.
pub fn latest_acceptance_seq(db: &Connection, work: &str, actor: &str) -> Result<Option<i64>> {
    let row: Option<(i64, String, String)> = {
        let mut stmt = db.prepare_cached(
            "SELECT e.seq, e.kind, e.digest
             FROM events e
             WHERE e.work = ?1
               AND e.actor = ?2
               AND e.kind IN ('invitation_response', 'participation_left')
               AND e.seq > (
                 SELECT COALESCE(MAX(r.seq), 0)
                 FROM events r
                 WHERE r.work = ?1
                   AND ((r.target = ?2 AND r.kind = 'invitation')
                        OR (r.target = ?2 AND r.kind = 'persona_retired')
                        OR r.kind = 'activity_dissolved')
               )
             ORDER BY e.seq DESC
             LIMIT 1",
        )?;
        stmt.query_row(params![work, actor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?
    };
    let Some((seq, kind, digest)) = row else {
        return Ok(None);
    };
    if kind != "invitation_response" {
        return Ok(None);
    }
    let body: Value = object(db, &digest)?;
    if body["accept"] == true {
        Ok(Some(seq))
    } else {
        Ok(None)
    }
}

/// True when `actor` currently holds an accepted participation in `work`.
pub fn is_accepted_participant(db: &Connection, work: &str, actor: &str) -> Result<bool> {
    Ok(latest_acceptance_seq(db, work, actor)?.is_some())
}

pub fn events(db: &Connection, work: &str, actor: &str, after: i64) -> Result<Vec<Value>> {
    let acceptance_seq = latest_acceptance_seq(db, work, actor)?;
    let mut statement = db.prepare(
        "SELECT e.seq,e.actor,e.target,e.kind,e.digest,e.invocation,e.created
         FROM events e
         WHERE e.work=?1 AND e.seq>?2 AND
           (e.target=?3 OR
             (e.target='*'
              AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?3 AND j.kind='invitation' AND j.seq<=e.seq)
              AND (e.kind IN ('requirements_amended','activity_dissolved','activity_reopened','invitation_response')
                   OR (?4 IS NOT NULL AND e.seq>=?4))))
         ORDER BY e.seq",
    )?;
    let rows = statement
        .query_map(params![work, after, actor, acceptance_seq], |r| {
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
    "explicit_resume",
    "requirements_amended",
    "uncertain_effect",
    "recovered_invocation",
];

/// Both the scheduler and the local inspector use this read. Do not consume an
/// event, lift a hold, or include a deadline in the arrival check.
pub fn wait_signal(db: &Connection, part: &super::protocol::Participation) -> Result<Option<WaitSignal>> {
    if part.declined || part.departure.is_some() || part.closed_by_activity.is_some() {
        return Ok(None);
    }
    let super::protocol::Continuation::Wait { on_events, on_peer_settled, on_peer_publication, .. } = &part.continuation else { return Ok(None) };
    // Only a completely unfiltered wait defaults to any inbox arrival.
    let check_inbox = !on_events.is_empty() || (on_peer_settled.is_empty() && on_peer_publication.is_empty());
    if check_inbox {
        if let Some(event) = matching_event_inner(db, &part.work, &part.persona, part.cursor, on_events, false)? {
            return Ok(Some(WaitSignal::Inbox { event }));
        }
    }
    // Always honor explicit operator overrides (mandate amendments, explicit resume)
    // and Lane C crash recovery notices (uncertain_effect, recovered_invocation)
    // even when waiting on narrow event filters, peer settlement, or peer publication.
    // Continuation::Stop never reaches wait_signal and remains asleep.
    if !check_inbox || !on_events.is_empty() {
        if let Some(event) = matching_event_inner(db, &part.work, &part.persona, part.cursor, HIGH_PRIORITY_WAIT_EVENTS, true)? {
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
    Ok(matching_event_inner(db, work, actor, after, kinds, false)?.is_some())
}

pub(super) fn has_high_priority_arrival(
    db: &Connection,
    work: &str,
    actor: &str,
    after: i64,
) -> Result<bool> {
    Ok(matching_event_inner(db, work, actor, after, HIGH_PRIORITY_WAIT_EVENTS, true)?.is_some())
}

fn matching_event_inner<S: AsRef<str>>(
    db: &Connection,
    work: &str,
    actor: &str,
    after: i64,
    kinds: &[S],
    high_priority_override: bool,
) -> Result<Option<i64>> {
    let specific = kinds.iter().any(|k| k.as_ref().starts_with("human_request:"));
    let acceptance_seq = latest_acceptance_seq(db, work, actor)?;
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
    let mut query = db.prepare(
        "SELECT e.kind, e.actor, e.target, e.invocation,
        CASE WHEN e.kind='tool_result' AND e.invocation IS NOT NULL AND e.actor=?3
        THEN EXISTS(SELECT 1 FROM outbox o WHERE o.invocation=e.invocation AND o.state IN ('completed','superseded')
            AND o.id=(SELECT CASE WHEN json_valid(CAST(bytes AS TEXT)) THEN json_extract(CAST(bytes AS TEXT),'$.effect') END FROM objects WHERE digest=e.digest))
        ELSE 0 END,
        CASE WHEN ?4 AND e.invocation IS NULL AND e.target=?3 AND e.kind IN ('user_message','human_request_progress')
        THEN (SELECT CASE WHEN json_valid(CAST(bytes AS TEXT)) THEN json_extract(CAST(bytes AS TEXT),'$.human_request') END FROM objects WHERE digest=e.digest) END, e.seq
        FROM events e WHERE e.work=?1 AND e.seq>?2 AND
        (e.target=?3 OR
          (e.target='*'
           AND EXISTS(SELECT 1 FROM events j WHERE j.work=e.work AND j.target=?3 AND j.kind='invitation' AND j.seq<=e.seq)
           AND (e.kind IN ('requirements_amended','activity_dissolved','activity_reopened','invitation_response')
                OR (?5 IS NOT NULL AND e.seq>=?5))))
        ORDER BY e.seq ASC",
    )?;
    let mut rows=query.query(params![work,after,actor,specific,acceptance_seq])?;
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
        // High-priority overrides require direct actor targeting for explicit_resume
        // and Lane C recovery notices, while allowing target == '*' requirements_amended.
        if high_priority_override
            && matches!(
                kind.as_str(),
                "explicit_resume" | "uncertain_effect" | "recovered_invocation"
            )
            && target != actor
        {
            continue;
        }
        let report: Option<String> = row.get(5)?;
        if report.is_some_and(|handle| kinds.iter().any(|k| super::human_requests::newer_report(k.as_ref(), &handle))) {
            return Ok(Some(row.get(6)?));
        }
        // Restrict `"peer_message"` matching strictly to direct `target == actor` events.
        let incoming_peer_message = event_actor != actor
            && target == actor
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
                    | "participation_left"
                    | "invitation_response"
                    | "commitment_changed"
                    | "outcome_changed"
                    | "responsibility_accepted"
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
                | "configuration_changed"
                | "persona_retired"
                | "operator_render"
                | "inference_recovery_scheduled"
                | "provider_failure"
                | "context_recovery_scheduled"
                | "output_recovery_scheduled"
                | "character_input_unverified"
                | "runner_failure"
                | "activity_execution_ended"
        );
        if (kinds.is_empty() && !runtime_bookkeeping)
            || kinds
                .iter()
                .any(|requested| wait_event_matches(requested.as_ref(), kind.as_str(), incoming_peer_message))
        {
            return Ok(Some(row.get(6)?));
        }
    }
    Ok(None)
}

pub(super) fn wait_event_matches(
    requested: &str,
    kind: &str,
    incoming_peer_message: bool,
) -> bool {
    if requested == kind {
        return true;
    }
    match requested {
        "peer_message" => incoming_peer_message,
        "agreement" => matches!(kind, "agreement_proposed" | "agreement_response"),
        "result_review" => kind == "package_review",
        "delivery" | "result_delivery" => matches!(kind, "delivery" | "request_delivery"),
        "request_status" => matches!(kind, "request_joined" | "request_declined" | "request_left"),
        "request_return" => matches!(
            kind,
            "request_reply" | "request_delivery" | "request_declined" | "request_left"
        ),
        _ => false,
    }
}
pub fn stopped(db: &Connection, work: &str, actor: &str) -> Result<Option<Value>> {
    let ended: Option<(i64, String)> = db.query_row(
        "SELECT h.revision, CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.last_dissolution') END
         FROM heads h JOIN objects o ON o.digest=h.digest WHERE h.kind='work' AND h.id=?1
         AND json_valid(CAST(o.bytes AS TEXT))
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

pub(super) fn has_table(db: &Connection, name: &str) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
    )?;
    Ok(stmt.query_row([name], |r| r.get(0))?)
}

/// Current indexed head of a workspace file tracked for optimistic concurrency
/// and in-flight outbox claim coordination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFileHead {
    pub path: String,
    pub sha256: String,
    pub bytes: usize,
    pub author: String,
    pub work: String,
    pub invocation: String,
    pub operation: String,
    pub outbox_id: Option<String>,
    pub updated: i64,
}

pub fn get_workspace_file(db: &Connection, path: &str) -> Result<Option<WorkspaceFileHead>> {
    if !has_table(db, "workspace_files")? {
        return Ok(None);
    }
    let mut stmt = db.prepare_cached(
        "SELECT path, sha256, bytes, author, work, invocation, operation, outbox_id, updated
         FROM workspace_files
         WHERE path = ?1",
    )?;
    let row = stmt
        .query_row([path], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i64>(8)?,
            ))
        })
        .optional()?;
    row.map(
        |(path, sha256, bytes, author, work, invocation, operation, outbox_id, updated)| {
            Ok(WorkspaceFileHead {
                path,
                sha256,
                bytes: usize::try_from(bytes)?,
                author,
                work,
                invocation,
                operation,
                outbox_id,
                updated,
            })
        },
    )
    .transpose()
}

fn has_workspace_file_pending_columns(db: &Connection) -> Result<bool> {
    let mut stmt = db.prepare_cached(
        "SELECT COUNT(*) = 4 FROM pragma_table_info('workspace_files')
         WHERE name IN ('pending_author', 'pending_work', 'pending_invocation', 'pending_operation')",
    )?;
    Ok(stmt.query_row([], |r| r.get(0))?)
}

pub fn upsert_workspace_file(db: &Connection, head: &WorkspaceFileHead) -> Result<()> {
    let bytes = i64::try_from(head.bytes)?;
    if has_workspace_file_pending_columns(db)? {
        let (pending_author, pending_work, pending_invocation, pending_operation) =
            if head.outbox_id.is_some() {
                (
                    Some(head.author.as_str()),
                    Some(head.work.as_str()),
                    Some(head.invocation.as_str()),
                    Some(head.operation.as_str()),
                )
            } else {
                (None, None, None, None)
            };
        let mut stmt = db.prepare_cached(
            "INSERT INTO workspace_files(
                 path, sha256, bytes, author, work, invocation, operation, outbox_id, updated,
                 pending_author, pending_work, pending_invocation, pending_operation
             )
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(path) DO UPDATE SET
                 sha256 = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.sha256 ELSE excluded.sha256 END,
                 bytes = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.bytes ELSE excluded.bytes END,
                 author = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.author ELSE excluded.author END,
                 work = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.work ELSE excluded.work END,
                 invocation = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.invocation ELSE excluded.invocation END,
                 operation = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.operation ELSE excluded.operation END,
                 outbox_id = excluded.outbox_id,
                 updated = excluded.updated,
                 pending_author = excluded.pending_author,
                 pending_work = excluded.pending_work,
                 pending_invocation = excluded.pending_invocation,
                 pending_operation = excluded.pending_operation",
        )?;
        stmt.execute(params![
            head.path,
            head.sha256,
            bytes,
            head.author,
            head.work,
            head.invocation,
            head.operation,
            head.outbox_id,
            head.updated,
            pending_author,
            pending_work,
            pending_invocation,
            pending_operation,
        ])?;
        return Ok(());
    }
    let mut stmt = db.prepare_cached(
        "INSERT INTO workspace_files(path, sha256, bytes, author, work, invocation, operation, outbox_id, updated)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(path) DO UPDATE SET
             sha256 = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.sha256 ELSE excluded.sha256 END,
             bytes = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.bytes ELSE excluded.bytes END,
             author = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.author ELSE excluded.author END,
             work = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.work ELSE excluded.work END,
             invocation = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.invocation ELSE excluded.invocation END,
             operation = CASE WHEN workspace_files.sha256 != '' AND excluded.outbox_id IS NOT NULL THEN workspace_files.operation ELSE excluded.operation END,
             outbox_id = excluded.outbox_id,
             updated = excluded.updated",
    )?;
    stmt.execute(params![
        head.path,
        head.sha256,
        bytes,
        head.author,
        head.work,
        head.invocation,
        head.operation,
        head.outbox_id,
        head.updated,
    ])?;
    Ok(())
}

pub fn clear_workspace_file_outbox(
    db: &Connection,
    path: &str,
    outbox_id: &str,
    final_sha256: Option<(&str, usize)>,
    now: i64,
) -> Result<()> {
    if !has_table(db, "workspace_files")? {
        return Ok(());
    }
    let has_pending = has_workspace_file_pending_columns(db)?;
    match final_sha256 {
        Some((sha256, bytes)) => {
            let bytes = i64::try_from(bytes)?;
            let mut stmt = if has_pending {
                db.prepare_cached(
                    "UPDATE workspace_files
                     SET sha256 = ?3,
                         bytes = ?4,
                         author = COALESCE(pending_author, author),
                         work = COALESCE(pending_work, work),
                         invocation = COALESCE(pending_invocation, invocation),
                         operation = COALESCE(pending_operation, operation),
                         pending_author = NULL,
                         pending_work = NULL,
                         pending_invocation = NULL,
                         pending_operation = NULL,
                         outbox_id = NULL,
                         updated = ?5
                     WHERE path = ?1 AND outbox_id = ?2",
                )?
            } else {
                db.prepare_cached(
                    "UPDATE workspace_files
                     SET sha256 = ?3, bytes = ?4, outbox_id = NULL, updated = ?5
                     WHERE path = ?1 AND outbox_id = ?2",
                )?
            };
            stmt.execute(params![path, outbox_id, sha256, bytes, now])?;
        }
        None => {
            let mut del = db.prepare_cached(
                "DELETE FROM workspace_files
                 WHERE path = ?1 AND outbox_id = ?2 AND sha256 = ''",
            )?;
            del.execute(params![path, outbox_id])?;
            let mut stmt = if has_pending {
                db.prepare_cached(
                    "UPDATE workspace_files
                     SET outbox_id = NULL,
                         pending_author = NULL,
                         pending_work = NULL,
                         pending_invocation = NULL,
                         pending_operation = NULL,
                         updated = ?3
                     WHERE path = ?1 AND outbox_id = ?2",
                )?
            } else {
                db.prepare_cached(
                    "UPDATE workspace_files
                     SET outbox_id = NULL, updated = ?3
                     WHERE path = ?1 AND outbox_id = ?2",
                )?
            };
            stmt.execute(params![path, outbox_id, now])?;
        }
    }
    Ok(())
}

pub fn clear_outbox_claims_for(db: &Connection, outbox_id: &str) -> Result<()> {
    if !has_table(db, "workspace_files")? {
        return Ok(());
    }
    let has_pending = has_workspace_file_pending_columns(db)?;
    let mut del = db.prepare_cached(
        "DELETE FROM workspace_files WHERE outbox_id = ?1 AND sha256 = ''",
    )?;
    del.execute([outbox_id])?;
    let mut stmt = if has_pending {
        db.prepare_cached(
            "UPDATE workspace_files
             SET outbox_id = NULL,
                 pending_author = NULL,
                 pending_work = NULL,
                 pending_invocation = NULL,
                 pending_operation = NULL
             WHERE outbox_id = ?1",
        )?
    } else {
        db.prepare_cached("UPDATE workspace_files SET outbox_id = NULL WHERE outbox_id = ?1")?
    };
    stmt.execute([outbox_id])?;
    Ok(())
}

fn collect_workspace_file_heads(
    rows: Vec<(
        String,
        String,
        i64,
        String,
        String,
        String,
        String,
        Option<String>,
        i64,
    )>,
) -> Result<Vec<WorkspaceFileHead>> {
    rows.into_iter()
        .map(
            |(path, sha256, bytes, author, work, invocation, operation, outbox_id, updated)| {
                Ok(WorkspaceFileHead {
                    path,
                    sha256,
                    bytes: usize::try_from(bytes)?,
                    author,
                    work,
                    invocation,
                    operation,
                    outbox_id,
                    updated,
                })
            },
        )
        .collect()
}

pub fn list_workspace_files(db: &Connection, work: &str) -> Result<Vec<WorkspaceFileHead>> {
    if !has_table(db, "workspace_files")? {
        return Ok(Vec::new());
    }
    let mut stmt = db.prepare_cached(
        "SELECT path, sha256, bytes, author, work, invocation, operation, outbox_id, updated
         FROM workspace_files
         WHERE work = ?1
         ORDER BY updated DESC, path ASC",
    )?;
    let rows = stmt
        .query_map([work], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i64>(8)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    collect_workspace_file_heads(rows)
}

/// List all tracked workspace files across all works sharing this workspace store,
/// so `workspace_file_heads` never hides an existing file written by an earlier work.
pub fn list_all_workspace_files(db: &Connection) -> Result<Vec<WorkspaceFileHead>> {
    if !has_table(db, "workspace_files")? {
        return Ok(Vec::new());
    }
    let mut stmt = db.prepare_cached(
        "SELECT path, sha256, bytes, author, work, invocation, operation, outbox_id, updated
         FROM workspace_files
         ORDER BY updated DESC, path ASC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i64>(8)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    collect_workspace_file_heads(rows)
}

/// Work-scoped web cache entry pointing to an immutable retained receipt object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebCacheEntry {
    pub work: String,
    pub kind: String,
    pub cache_key: String,
    pub receipt_digest: String,
    pub actor: String,
    pub stored_at: i64,
}

pub fn get_web_cache(
    db: &Connection,
    work: &str,
    kind: &str,
    cache_key: &str,
    min_stored_at: i64,
) -> Result<Option<WebCacheEntry>> {
    if !has_table(db, "web_cache")? {
        return Ok(None);
    }
    let mut stmt = db.prepare_cached(
        "SELECT work, kind, cache_key, receipt_digest, actor, stored_at
         FROM web_cache
         WHERE work = ?1 AND kind = ?2 AND cache_key = ?3 AND stored_at >= ?4",
    )?;
    let row = stmt
        .query_row(params![work, kind, cache_key, min_stored_at], |r| {
            Ok(WebCacheEntry {
                work: r.get(0)?,
                kind: r.get(1)?,
                cache_key: r.get(2)?,
                receipt_digest: r.get(3)?,
                actor: r.get(4)?,
                stored_at: r.get(5)?,
            })
        })
        .optional()?;
    Ok(row)
}

pub fn put_web_cache(
    db: &Connection,
    work: &str,
    kind: &str,
    cache_key: &str,
    receipt_digest: &str,
    actor: &str,
    now: i64,
) -> Result<()> {
    let receipt_digest = receipt_digest
        .strip_prefix("object:")
        .unwrap_or(receipt_digest);
    let mut stmt = db.prepare_cached(
        "INSERT INTO web_cache(work, kind, cache_key, receipt_digest, actor, stored_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(work, kind, cache_key) DO UPDATE SET
             receipt_digest = excluded.receipt_digest,
             actor = excluded.actor,
             stored_at = excluded.stored_at",
    )?;
    stmt.execute(params![work, kind, cache_key, receipt_digest, actor, now])?;
    Ok(())
}

/// Record indexed provenance and visibility (`"private"`, `"work"`, or `"public"`)
/// for a retained content-addressed object.
pub fn record_object_provenance(
    db: &Connection,
    digest: &str,
    work: &str,
    actor: &str,
    kind: &str,
    tool: Option<&str>,
    visibility: &str,
    source_event_seq: i64,
) -> Result<()> {
    let digest = digest.strip_prefix("object:").unwrap_or(digest);
    let mut stmt = db.prepare_cached(
        "INSERT INTO object_provenance(digest, work, actor, kind, tool, visibility, source_event_seq)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(digest, source_event_seq) DO UPDATE SET
             work = excluded.work,
             actor = excluded.actor,
             kind = excluded.kind,
             tool = COALESCE(excluded.tool, object_provenance.tool),
             visibility = excluded.visibility",
    )?;
    stmt.execute(params![
        digest,
        work,
        actor,
        kind,
        tool,
        visibility,
        source_event_seq
    ])?;
    Ok(())
}

/// Active `package_review` head records in `work` whose `subject.delivery` is null
/// (pre-delivery proposed-package reviews).
pub fn pre_delivery_package_reviews(db: &Connection, work: &str) -> Result<Vec<Record>> {
    let rows: Vec<Reference> = {
        let mut query = db.prepare_cached(
            "SELECT h.id, h.revision, h.digest
             FROM heads h
             JOIN versions v ON v.kind = h.kind AND v.id = h.id AND v.revision = h.revision AND v.digest = h.digest
             JOIN objects o ON o.digest = h.digest
             WHERE h.kind = 'package_review'
               AND json_valid(CAST(o.bytes AS TEXT))
               AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1
               AND json_extract(CAST(o.bytes AS TEXT), '$.subject.delivery') IS NULL
             ORDER BY v.rowid ASC",
        )?;
        let collected = query
            .query_map([work], |row| {
                Ok(Reference {
                    kind: "package_review".into(),
                    id: row.get(0)?,
                    revision: row.get(1)?,
                    digest: row.get(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
    let mut records = Vec::with_capacity(rows.len());
    for reference in rows {
        let body: Value = object(db, &reference.digest)?;
        if body["work"] == work && body["subject"]["delivery"].is_null() {
            records.push(Record { reference, body });
        }
    }
    Ok(records)
}

/// Latest `versions.rowid` among `delivery` versions belonging to `work`, used as
/// a freshness fence for shared delivery records.
pub fn latest_work_delivery_rowid(db: &Connection, work: &str) -> Result<Option<i64>> {
    let mut stmt = db.prepare_cached(
        "SELECT MAX(v.rowid)
         FROM versions v
         JOIN objects o ON o.digest = v.digest
         WHERE v.kind = 'delivery'
           AND json_valid(CAST(o.bytes AS TEXT))
           AND json_extract(CAST(o.bytes AS TEXT), '$.work') = ?1",
    )?;
    let rowid: Option<i64> = stmt.query_row([work], |r| r.get(0))?;
    Ok(rowid)
}
