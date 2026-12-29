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
    let ino = {
        let _ = meta;
        0u64
    };
    Some(VerifiedSchemaKey { path, ino })
}

static VERIFIED_STORE_SCHEMAS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<VerifiedSchemaKey, bool>>,
> = std::sync::OnceLock::new();

/// Evict any cached schema verification entries for `path` (accepting either a
/// workspace root directory or a direct `neural.sqlite` path) so external
/// replacements such as `archive::restore` always re-verify format and WAL mode.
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
    guard.retain(|k, _| !targets.iter().any(|t| t == &k.path));
}

pub struct Store {
    pub root: PathBuf,
    pub db: Connection,
}

fn add_column_if_missing(db: &Connection, sql: &str) -> Result<()> {
    match db.execute(sql, []) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(_, Some(ref msg)))
            if msg.to_ascii_lowercase().contains("duplicate column name") =>
        {
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

fn ensure_delegated_tasks_model_columns(db: &Connection) -> Result<()> {
    let mut table_exists = false;
    let mut has_model = false;
    let mut has_name = false;
    let mut stmt = db.prepare("PRAGMA table_info(delegated_tasks)")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for col in rows {
        let col = col?;
        table_exists = true;
        if col == "effective_model" {
            has_model = true;
        } else if col == "effective_model_name" {
            has_name = true;
        }
    }
    drop(stmt);
    if !table_exists {
        return Ok(());
    }
    if !has_model {
        add_column_if_missing(
            db,
            "ALTER TABLE delegated_tasks ADD COLUMN effective_model TEXT",
        )?;
    }
    if !has_name {
        add_column_if_missing(
            db,
            "ALTER TABLE delegated_tasks ADD COLUMN effective_model_name TEXT",
        )?;
    }
    Ok(())
}

pub fn ensure_delegated_tasks_execution_columns(db: &Connection) -> Result<()> {
    let mut table_exists = false;
    let mut has_surface = false;
    let mut has_transport = false;
    let mut has_reason = false;
    let mut stmt = db.prepare("PRAGMA table_info(delegated_tasks)")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for col in rows {
        let col = col?;
        table_exists = true;
        if col == "execution_surface" {
            has_surface = true;
        } else if col == "execution_transport" {
            has_transport = true;
        } else if col == "failover_reason" {
            has_reason = true;
        }
    }
    drop(stmt);
    if !table_exists {
        return Ok(());
    }
    if !has_surface {
        add_column_if_missing(
            db,
            "ALTER TABLE delegated_tasks ADD COLUMN execution_surface TEXT",
        )?;
    }
    if !has_transport {
        add_column_if_missing(
            db,
            "ALTER TABLE delegated_tasks ADD COLUMN execution_transport TEXT",
        )?;
    }
    if !has_reason {
        add_column_if_missing(
            db,
            "ALTER TABLE delegated_tasks ADD COLUMN failover_reason TEXT",
        )?;
    }
    Ok(())
}

pub fn delegated_tasks_has_execution_columns(db: &Connection) -> bool {
    let mut has_surface = false;
    let mut has_transport = false;
    let mut has_reason = false;
    if let Ok(mut stmt) = db.prepare("PRAGMA table_info(delegated_tasks)") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                if col == "execution_surface" {
                    has_surface = true;
                } else if col == "execution_transport" {
                    has_transport = true;
                } else if col == "failover_reason" {
                    has_reason = true;
                }
            }
        }
    }
    has_surface && has_transport && has_reason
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
            INSERT INTO metadata VALUES('format','neural-runtime-v3');
            CREATE TABLE objects(digest TEXT PRIMARY KEY, media TEXT NOT NULL, bytes BLOB NOT NULL);
            CREATE TABLE heads(kind TEXT NOT NULL,id TEXT NOT NULL,revision INTEGER NOT NULL,digest TEXT NOT NULL REFERENCES objects(digest),PRIMARY KEY(kind,id));
            CREATE TABLE versions(kind TEXT NOT NULL,id TEXT NOT NULL,revision INTEGER NOT NULL,digest TEXT NOT NULL REFERENCES objects(digest),invocation TEXT,created INTEGER NOT NULL,PRIMARY KEY(kind,id,revision));
            CREATE INDEX versions_kind_created ON versions(kind,created DESC);
            CREATE INDEX versions_invocation_kind ON versions(invocation,kind);
            CREATE INDEX versions_digest ON versions(digest);
            CREATE INDEX versions_kind_rowid ON versions(kind);
            CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT,work TEXT NOT NULL,actor TEXT NOT NULL,target TEXT NOT NULL,kind TEXT NOT NULL,digest TEXT NOT NULL REFERENCES objects(digest),invocation TEXT,created INTEGER NOT NULL);
            CREATE INDEX event_delivery ON events(work,target,seq);
            CREATE INDEX event_invocation_kind ON events(invocation,kind);
            CREATE INDEX events_kind_seq ON events(kind,seq);
            CREATE INDEX events_work_actor_kind_seq ON events(work,actor,kind,seq);
            CREATE INDEX events_work_kind_seq ON events(work,kind,seq);
            CREATE INDEX events_work_target_kind_seq ON events(work,target,kind,seq);
            CREATE INDEX events_work_actor_seq ON events(work,actor,seq);
            CREATE INDEX events_work_seq ON events(work,seq);
            CREATE INDEX events_invocation_work_seq ON events(invocation,work,seq);
            CREATE INDEX events_actor_seq ON events(actor,seq);
            CREATE INDEX events_target_seq ON events(target,seq);
            CREATE INDEX events_digest ON events(digest);
            CREATE TABLE invocations(id TEXT PRIMARY KEY,work TEXT NOT NULL,actor TEXT NOT NULL,state TEXT NOT NULL,snapshot TEXT NOT NULL REFERENCES objects(digest),response TEXT REFERENCES objects(digest),receipt TEXT REFERENCES objects(digest),created INTEGER NOT NULL,updated INTEGER NOT NULL);
            CREATE UNIQUE INDEX one_decision_authority ON invocations(actor) WHERE state IN ('prepared','dispatched','responded');
            CREATE INDEX invocation_work ON invocations(work,created);
            CREATE INDEX invocation_actor_state ON invocations(actor,state,updated);
            CREATE INDEX invocation_state_updated ON invocations(state,updated);
            CREATE INDEX invocations_work_actor_state ON invocations(work,actor,state);
            CREATE INDEX invocations_work_state ON invocations(work,state);
            CREATE INDEX invocations_updated ON invocations(updated);
            CREATE INDEX invocations_actor_updated ON invocations(actor,updated DESC);
            CREATE INDEX invocations_snapshot ON invocations(snapshot);
            CREATE INDEX invocations_response ON invocations(response) WHERE response IS NOT NULL;
            CREATE INDEX invocations_receipt ON invocations(receipt) WHERE receipt IS NOT NULL;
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
            CREATE INDEX idx_workspace_files_work_idle ON workspace_files(work) WHERE outbox_id IS NULL;
            CREATE TABLE web_cache(work TEXT NOT NULL,kind TEXT NOT NULL,cache_key TEXT NOT NULL,receipt_digest TEXT NOT NULL,actor TEXT NOT NULL,stored_at INTEGER NOT NULL,PRIMARY KEY(work,kind,cache_key));
            CREATE TABLE object_provenance(digest TEXT NOT NULL,work TEXT NOT NULL,actor TEXT NOT NULL,kind TEXT NOT NULL,tool TEXT,visibility TEXT NOT NULL,source_event_seq INTEGER NOT NULL,PRIMARY KEY(digest,source_event_seq));
            CREATE INDEX idx_object_provenance_work_kind_seq ON object_provenance(work,kind,source_event_seq DESC,tool,actor,digest);
            CREATE TABLE deletion_tombstone(digest TEXT PRIMARY KEY,reason TEXT NOT NULL,actor TEXT NOT NULL,deleted_at INTEGER NOT NULL);
            CREATE TABLE enrolled_pools(pool_id TEXT PRIMARY KEY,vendor TEXT NOT NULL,surface TEXT NOT NULL,role TEXT NOT NULL,label TEXT NOT NULL,account_hint TEXT NOT NULL,endpoint TEXT,default_model TEXT,plan_slug TEXT,monthly_list_usd REAL,included_units REAL,enabled INTEGER NOT NULL DEFAULT 1,updated_unix INTEGER NOT NULL);
            CREATE TABLE quota_windows(pool_id TEXT NOT NULL REFERENCES enrolled_pools(pool_id) ON DELETE CASCADE,window_name TEXT NOT NULL,headroom REAL NOT NULL,remaining_units REAL,total_units REAL,reset_at_unix INTEGER,server_clock_skew_secs INTEGER NOT NULL DEFAULT 0,health_json TEXT NOT NULL,queue_depth INTEGER NOT NULL DEFAULT 0,ewma_latency_ms REAL NOT NULL DEFAULT 1500.0,marginal_usd REAL NOT NULL DEFAULT 0.0,updated_unix INTEGER NOT NULL,PRIMARY KEY(pool_id,window_name));
            CREATE TABLE probed_capabilities(wire_profile_id TEXT NOT NULL,endpoint_sha256 TEXT NOT NULL,model_id TEXT NOT NULL,structured_output_mode TEXT NOT NULL,context_window INTEGER,max_output_tokens INTEGER,supports_thinking INTEGER NOT NULL DEFAULT 0,supports_vision INTEGER NOT NULL DEFAULT 0,is_llama_cpp INTEGER NOT NULL DEFAULT 0,probed_unix INTEGER NOT NULL,PRIMARY KEY(wire_profile_id,endpoint_sha256,model_id));
            CREATE TABLE delegated_tasks(task_id TEXT PRIMARY KEY,work TEXT NOT NULL,actor TEXT NOT NULL,invocation TEXT NOT NULL REFERENCES invocations(id),outbox_id TEXT UNIQUE REFERENCES outbox(id),surface TEXT NOT NULL,status TEXT NOT NULL,brief_digest TEXT NOT NULL REFERENCES objects(digest),result_digest TEXT REFERENCES objects(digest),lease_token_hash TEXT NOT NULL,lease_expires_at INTEGER NOT NULL,pid INTEGER,proc_start_ticks INTEGER,revision INTEGER NOT NULL DEFAULT 1,created INTEGER NOT NULL,updated INTEGER NOT NULL,effective_model TEXT,effective_model_name TEXT,execution_surface TEXT,execution_transport TEXT,failover_reason TEXT);
            CREATE INDEX idx_delegated_tasks_work_status ON delegated_tasks(work,status,updated DESC);
            CREATE INDEX idx_delegated_tasks_actor_status ON delegated_tasks(actor,status);
            CREATE TABLE delegated_consultations(consultation_id TEXT PRIMARY KEY,task_id TEXT NOT NULL REFERENCES delegated_tasks(task_id) ON DELETE CASCADE,work TEXT NOT NULL,target_actor TEXT NOT NULL,question_digest TEXT NOT NULL REFERENCES objects(digest),question_event_seq INTEGER REFERENCES events(seq),answer_digest TEXT REFERENCES objects(digest),answer_invocation TEXT REFERENCES invocations(id),status TEXT NOT NULL,created INTEGER NOT NULL,answered_at INTEGER,expires_at INTEGER NOT NULL);
            CREATE INDEX idx_delegated_consultations_task_status ON delegated_consultations(task_id,status,created DESC);
            CREATE INDEX idx_delegated_consultations_target_status ON delegated_consultations(target_actor,status);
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
        Self::open_with_pragmas(
            root,
            "PRAGMA trusted_schema = OFF; PRAGMA journal_size_limit = 67108864; PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -32768; PRAGMA mmap_size = 268435456; PRAGMA analysis_limit = 400;",
        )
    }

    pub fn open_lightweight(root: &Path) -> Result<Self> {
        Self::open_with_pragmas(
            root,
            "PRAGMA trusted_schema = OFF; PRAGMA journal_size_limit = 67108864; PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -4096; PRAGMA mmap_size = 0; PRAGMA analysis_limit = 400;",
        )
    }

    fn open_with_pragmas(root: &Path, pragmas: &str) -> Result<Self> {
        let root = root.canonicalize()?;
        let db_path = root.join("neural.sqlite");
        let db = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(30))?;
        db.execute_batch(pragmas)?;
        let initial_key = verified_schema_key(&db_path);
        let cached_is_wal = initial_key.as_ref().and_then(|key| {
            let cache = VERIFIED_STORE_SCHEMAS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(key).copied()
        });
        if let Some(is_wal) = cached_is_wal {
            apply_synchronous_for_journal_mode(&db, is_wal)?;
        } else {
            let format: String =
                db.query_row("SELECT value FROM metadata WHERE key='format'", [], |r| {
                    r.get(0)
                })?;
            if format != "neural-runtime-v3" {
                return Err(failure("unsupported neural runtime format"));
            }
            let journal_mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
            let journal_mode = if journal_mode.eq_ignore_ascii_case("wal") {
                journal_mode
            } else {
                db.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?
            };
            if !journal_mode.eq_ignore_ascii_case("wal")
                && !journal_mode.eq_ignore_ascii_case("delete")
                && !journal_mode.eq_ignore_ascii_case("persist")
                && !journal_mode.eq_ignore_ascii_case("truncate")
            {
                return Err(failure(format!(
                    "SQLite journal mode is unsupported on this filesystem (reported '{journal_mode}')"
                )));
            }
            let is_wal = configure_synchronous_for_mode(&db, &journal_mode)?;
            ensure_delegated_tasks_model_columns(&db)?;
            ensure_delegated_tasks_execution_columns(&db)?;
            let _ = db.execute_batch("PRAGMA optimize;");
            if let Some(final_key) = verified_schema_key(&db_path) {
                let cache = VERIFIED_STORE_SCHEMAS
                    .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
                let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                if guard.len() > 512 {
                    guard.clear();
                }
                guard.insert(final_key, is_wal);
            }
        }
        Ok(Self { root, db })
    }

    pub fn delegated_tasks_has_model_columns(db: &Connection) -> bool {
        let mut has_model = false;
        let mut has_name = false;
        if let Ok(mut stmt) = db.prepare("PRAGMA table_info(delegated_tasks)") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
                for col in rows.flatten() {
                    if col == "effective_model" {
                        has_model = true;
                    } else if col == "effective_model_name" {
                        has_name = true;
                    }
                }
            }
        }
        has_model && has_name
    }

    pub fn ensure_delegated_tasks_execution_columns(db: &Connection) -> Result<()> {
        ensure_delegated_tasks_execution_columns(db)
    }

    pub fn delegated_tasks_has_execution_columns(db: &Connection) -> bool {
        delegated_tasks_has_execution_columns(db)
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
        let _ = self
            .db
            .execute_batch("PRAGMA analysis_limit = 400; PRAGMA optimize;");
        self.db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

fn apply_synchronous_for_journal_mode(db: &Connection, is_wal: bool) -> Result<()> {
    let pragma = if is_wal {
        "PRAGMA synchronous = NORMAL;"
    } else {
        "PRAGMA synchronous = FULL;"
    };
    db.execute_batch(pragma)?;
    Ok(())
}

fn configure_synchronous_for_mode(db: &Connection, journal_mode: &str) -> Result<bool> {
    let is_wal = journal_mode.eq_ignore_ascii_case("wal");
    apply_synchronous_for_journal_mode(db, is_wal)?;
    Ok(is_wal)
}

fn percent_encode_sqlite_uri_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            ' ' => out.push_str("%20"),
            _ => out.push(ch),
        }
    }
    out
}

fn sqlite_uri(db_path: &Path, query: &str) -> String {
    let raw = db_path.to_string_lossy();
    #[cfg(windows)]
    let normalized = {
        let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let slashed = stripped.replace('\\', "/");
        if slashed.as_bytes().get(1) == Some(&b':') {
            format!("/{slashed}")
        } else {
            slashed
        }
    };
    #[cfg(not(windows))]
    let normalized = if raw.starts_with("//") {
        format!("/{}", raw.trim_start_matches('/'))
    } else {
        raw.into_owned()
    };
    let encoded = percent_encode_sqlite_uri_path(&normalized);
    if query.is_empty() {
        format!("file:{encoded}")
    } else {
        format!("file:{encoded}?{query}")
    }
}

fn is_readonly_open_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(
                e.code,
                rusqlite::ErrorCode::ReadOnly
                    | rusqlite::ErrorCode::PermissionDenied
                    | rusqlite::ErrorCode::CannotOpen
                    | rusqlite::ErrorCode::SystemIoFailure
            )
    )
}

fn has_live_wal_sidecar(db_path: &Path) -> bool {
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    match std::fs::metadata(PathBuf::from(wal_os)) {
        Ok(meta) if meta.len() > 0 => return true,
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return true,
    }
    let mut shm_os = db_path.as_os_str().to_os_string();
    shm_os.push("-shm");
    match std::fs::metadata(PathBuf::from(shm_os)) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// An operator inspection needs neither a writable database nor a runner lock.
/// The first read pins a single version for every receipt and model in the view.
/// Dropping the connection releases the read transaction.
pub fn open_inspection(root: &Path) -> Result<Connection> {
    let db_path = root.join("neural.sqlite");
    let try_open = |immutable: bool| -> rusqlite::Result<Connection> {
        let db = if immutable {
            let uri = sqlite_uri(&db_path, "immutable=1");
            Connection::open_with_flags(
                uri,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
            )?
        } else {
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?
        };
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA trusted_schema = OFF; PRAGMA foreign_keys = ON; PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -16384; BEGIN DEFERRED;",
        )?;
        Ok(db)
    };
    let db = match try_open(false) {
        Ok(conn) => conn,
        Err(err)
            if is_readonly_open_error(&err)
                && db_path.is_file()
                && !has_live_wal_sidecar(&db_path) =>
        {
            try_open(true)?
        }
        Err(err) => return Err(err.into()),
    };
    let format: String =
        db.query_row("SELECT value FROM metadata WHERE key='format'", [], |row| row.get(0))?;
    if format != "neural-runtime-v3" {
        return Err(failure("Unsupported workspace format"));
    }
    Ok(db)
}

/// Read the workspace projection inside the caller's existing transaction.
/// Desktop inspection can therefore combine status, messages and artifact
/// metadata at one SQLite snapshot without acquiring the execution writer.
pub fn status(db: &Connection) -> Result<Value> {
    let counts = {
        let mut invocations = db.prepare_cached("SELECT state,COUNT(*) FROM invocations GROUP BY state")?;
        let mapped = invocations.query_map([], |r| Ok((r.get::<_, String>(0)?,r.get::<_, i64>(1)?)))?
            .collect::<std::result::Result<std::collections::BTreeMap<_,_>,_>>()?;
        mapped
    };
    let effect_counts = {
        let mut effects = db.prepare_cached("SELECT state,COUNT(*) FROM outbox GROUP BY state")?;
        let mapped = effects.query_map([], |r| Ok((r.get::<_, String>(0)?,r.get::<_, i64>(1)?)))?
            .collect::<std::result::Result<std::collections::BTreeMap<_,_>,_>>()?;
        mapped
    };
    let scopes = {
        let mut scopes=db.prepare_cached("SELECT scope FROM controls ORDER BY scope")?;
        let collected = scopes.query_map([],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
        collected
    };
    let controls=scopes.iter().map(|scope|super::controls::current(db,scope)).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect::<Vec<_>>();
    let outcomes=list(db,"outcome")?;
    let ownership=super::handoff::ownership(db,&outcomes)?;
    let (requests, unavailable) = super::human_requests::register::workspace(db)?;
    let mut status = json!({"format":"neural-runtime-v3","personas":list(db,"persona")?,
        "adoptions":list(db,"adoption")?,
        "lane_c_reconciliations":list(db,"lane_c_reconciliation")?,
        "configuration_changes":list(db,"configuration_change")?,
        "deployment_manifest_command":"ai-personas manifest",
        "work":list(db,"work")?,"participation":list(db,"participation")?,
        "human_task_roles":list(db,"human_task_role")?,
        "installations":list(db,"installation")?,
        "development":list(db,"development")?,
        "acceptances":list(db,"acceptance")?,"delivery_reviews":delivery_reviews(db)?,"delivery_package_reviews":delivery_package_reviews(db)?,"delivery_mandates":delivery_mandates(db,None)?,
        "agreements":list(db,"agreement")?,"agreement_positions":list(db,"agreement_position")?,
        "outcomes":outcomes,"outcome_ownership":ownership,"handoffs":super::handoff::offers(db,None)?,"deliveries":list(db,"delivery")?,"human_requests":requests,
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
    let mut query = db.prepare_cached("SELECT h.id,h.revision,i.work,w.revision,i.snapshot,
        CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT),'$.data.work.reference') END
        FROM heads h JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision
        JOIN objects b ON b.digest=h.digest JOIN invocations i ON i.id=v.invocation AND i.state='accepted'
        JOIN objects s ON s.digest=i.snapshot JOIN heads w ON w.kind='work' AND w.id=i.work
        WHERE h.kind='delivery' AND (?1 IS NULL OR i.work=?1)
        AND json_valid(CAST(b.bytes AS TEXT)) AND json_valid(CAST(s.bytes AS TEXT))
        AND i.work=CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.work') END
        AND i.actor=CASE WHEN json_valid(CAST(b.bytes AS TEXT)) THEN json_extract(CAST(b.bytes AS TEXT),'$.owner') END
        AND i.id=CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_extract(CAST(s.bytes AS TEXT),'$.invocation') END
        AND CASE WHEN json_valid(CAST(s.bytes AS TEXT)) THEN json_type(CAST(s.bytes AS TEXT),'$.data.work.reference') END='text'")?;
    let mut pairs = std::collections::BTreeMap::new();
    let mut rows = query.query([work])?;
    while let Some(r) = rows.next()? {
        let Some(version) = r.get::<_, Option<String>>(5)?.filter(|v| !v.is_empty()) else {
            continue;
        };
        let current = format!("work:{}@{}", r.get::<_, String>(2)?, r.get::<_, i64>(3)?);
        pairs.insert(
            format!("delivery:{}@{}", r.get::<_, String>(0)?, r.get::<_, i64>(1)?),
            json!({"delivered_under":version,"current_brief":current,"same_revision":version==current,
                "original_input":format!("object:{}",r.get::<_,String>(4)?)}),
        );
    }
    Ok(pairs)
}

// Keep the latest disposition used in the activity view and the complete
// history used by the package inspector on the same immutable review records.
fn visit_delivery_reviews(
    db: &Connection,
    work: Option<&str>,
    mut visit: impl FnMut(&str, Value),
) -> Result<()> {
    let rows: Vec<(String, i64, String, i64)> = if let Some(work_id) = work {
        let mut query = db.prepare_cached(
            "SELECT a.id, a.revision, a.digest, a.created
             FROM versions a
             JOIN objects ao ON ao.digest = a.digest
             WHERE a.kind = 'acceptance'
               AND json_valid(CAST(ao.bytes AS TEXT))
               AND CASE WHEN json_valid(CAST(ao.bytes AS TEXT)) THEN json_extract(CAST(ao.bytes AS TEXT), '$.delivery') END IN (
                 SELECT 'delivery:' || d.id || '@' || d.revision
                 FROM versions d
                 JOIN objects dobj ON dobj.digest = d.digest
                 WHERE d.kind = 'delivery'
                   AND json_valid(CAST(dobj.bytes AS TEXT))
                   AND CASE WHEN json_valid(CAST(dobj.bytes AS TEXT)) THEN json_extract(CAST(dobj.bytes AS TEXT), '$.work') END = ?1
               )
             ORDER BY a.rowid",
        )?;
        let collected = query
            .query_map([work_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    } else {
        let mut query = db.prepare_cached(
            "SELECT id,revision,digest,created FROM versions WHERE kind='acceptance' ORDER BY rowid",
        )?;
        let collected = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
    for (id, revision, digest, created) in rows {
        let review: Value = object(db, &digest)?;
        let delivery = review["delivery"]
            .as_str()
            .ok_or_else(|| failure("Review is missing its exact delivery"))?;
        visit(
            delivery,
            json!({"reference":format!("acceptance:{id}@{revision}"),"reviewer":review["user"],
                "accepted":review["accepted"],"reason":review["reason"],"created":created,
                "reviewed_brief":review["reviewed_brief"],"brief_at_review":review["brief_at_review"]}),
        );
    }
    Ok(())
}

fn delivery_reviews_inner(
    db: &Connection,
    work: Option<&str>,
) -> Result<std::collections::BTreeMap<String, Value>> {
    let mut latest = std::collections::BTreeMap::<String, Value>::new();
    visit_delivery_reviews(db, work, |delivery, mut review| {
        let count = latest
            .get(delivery)
            .and_then(|v| v["decision_count"].as_u64())
            .unwrap_or(0);
        review["decision_count"] = json!(count + 1);
        latest.insert(delivery.to_owned(), review);
    })?;
    Ok(latest)
}

pub fn delivery_reviews(db: &Connection) -> Result<std::collections::BTreeMap<String, Value>> {
    delivery_reviews_inner(db, None)
}

pub(super) fn delivery_reviews_for_work(
    db: &Connection,
    work: &str,
) -> Result<std::collections::BTreeMap<String, Value>> {
    delivery_reviews_inner(db, Some(work))
}

pub(super) fn operator_review_history(db:&Connection,deliveries:&std::collections::BTreeSet<String>)->Result<std::collections::BTreeMap<String,Vec<Value>>>{
    let mut history=std::collections::BTreeMap::new();
    visit_delivery_reviews(db,None,|delivery,review|{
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
    delivery_package_reviews_inner(db, None)
}

pub(super) fn delivery_package_reviews_for_work(
    db: &Connection,
    work: &str,
) -> Result<std::collections::BTreeMap<String, Value>> {
    delivery_package_reviews_inner(db, Some(work))
}

pub(super) fn is_independent_package_review(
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

pub(super) fn delivery_member_set(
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

pub(super) fn review_member_set(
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

fn delivery_package_reviews_inner(
    db: &Connection,
    work: Option<&str>,
) -> Result<std::collections::BTreeMap<String, Value>> {
    #[derive(Default)]
    struct VerdictCounts {
        total: u64,
        supported: u64,
        concern: u64,
        inconclusive: u64,
        self_reviews: u64,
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
        let raw_deliveries: Vec<(String, i64, Vec<u8>)> = if let Some(work_id) = work {
            let mut delivery_query = db.prepare_cached(
                "SELECT h.id, h.revision, o.bytes
                 FROM heads h
                 JOIN objects o ON o.digest=h.digest
                 WHERE h.kind='delivery'
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.work') END=?1",
            )?;
            let collected = delivery_query
                .query_map([work_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        } else {
            let mut delivery_query = db.prepare_cached(
                "SELECT h.id, h.revision, o.bytes
                 FROM heads h
                 JOIN objects o ON o.digest=h.digest
                 WHERE h.kind='delivery'",
            )?;
            let collected = delivery_query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        for (delivery_id, delivery_rev, bytes) in raw_deliveries {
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
    if work.is_some() && head_deliveries.is_empty() {
        return Ok(std::collections::BTreeMap::new());
    }

    // Post-issue `package_review` heads whose `$.subject.delivery` targets an exact delivery.
    {
        let raw_reviews: Vec<(String, i64, Vec<u8>)> = if let Some(work_id) = work {
            let mut query = db.prepare_cached(
                "SELECT h.id, h.revision, o.bytes
                 FROM heads h
                 JOIN objects o ON o.digest=h.digest
                 WHERE h.kind='package_review'
                   AND json_valid(CAST(o.bytes AS TEXT))
                   AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.subject.delivery') END IN (
                     SELECT 'delivery:' || d.id || '@' || d.revision
                     FROM versions d
                     JOIN objects dobj ON dobj.digest = d.digest
                     WHERE d.kind = 'delivery'
                       AND json_valid(CAST(dobj.bytes AS TEXT))
                       AND CASE WHEN json_valid(CAST(dobj.bytes AS TEXT)) THEN json_extract(CAST(dobj.bytes AS TEXT), '$.work') END = ?1
                   )",
            )?;
            let collected = query
                .query_map([work_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        } else {
            let mut query = db.prepare_cached(
                "SELECT h.id, h.revision, o.bytes
                 FROM heads h
                 JOIN objects o ON o.digest=h.digest
                 WHERE h.kind='package_review'",
            )?;
            let collected = query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        for (review_id, review_rev, bytes) in raw_reviews {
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
            let independent = is_independent_package_review(&review_body, owner_owned.as_deref());
            let review_ref = format!("package_review:{review_id}@{review_rev}");
            let verdict = review_body["verdict"].as_str();
            add_verdict(&mut counts, &mut seen, delivery, review_ref, verdict, independent);
        }
    }

    // Pre-issue `package_review:*` handles explicitly cited ONLY in `body["reviews"]`
    // (never `body["evidence"]`, which retains voided older-edition reviews).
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
            let review_bytes: Option<Vec<u8>> = {
                let mut cited_review_query = db.prepare_cached(
                    "SELECT o.bytes
                     FROM versions v
                     JOIN objects o ON o.digest=v.digest
                     WHERE v.kind='package_review' AND v.id=?1 AND v.revision=?2",
                )?;
                cited_review_query
                    .query_row(params![rev_id, rev_num], |r| r.get::<_, Vec<u8>>(0))
                    .optional()?
            };
            let Some(review_bytes) = review_bytes else {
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
            let independent = is_independent_package_review(&review_body, delivery_owner);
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
const BLOB_SHARD_MAX_BYTES: usize = 256 * 1024;
const BLOB_CACHE_MAX_ITEM_BYTES: usize = 128 * 1024;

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
        if data.len() > BLOB_CACHE_MAX_ITEM_BYTES || data.len() > BLOB_SHARD_MAX_BYTES {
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
    if bytes.len() <= BLOB_CACHE_MAX_ITEM_BYTES {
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

pub(super) struct PreparedPut {
    pub digest: String,
    pub objects: Vec<(&'static str, String, Vec<u8>)>,
}

fn split_snapshot_value(mut root: Value) -> Result<Option<PreparedPut>> {
    if !is_snapshot_json(&root) {
        return Ok(None);
    }
    let mut objects: Vec<(&'static str, String, Vec<u8>)> = Vec::with_capacity(20);
    let mut data_refs = serde_json::Map::new();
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
                                let ref_digest = crate::store::sha256_bytes(&field_bytes);
                                objects.push((
                                    "application/vnd.ap.snap-field+json",
                                    ref_digest.clone(),
                                    field_bytes,
                                ));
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
                            "peers_manifest",
                            "outcomes",
                            "deliveries",
                            "agreements",
                            "pre_delivery_package_reviews",
                            "development",
                            "your_relationship_notes",
                            "user_messages",
                            "open_user_communications",
                            "claimed_work_summary",
                            "open_human_requests",
                            "peer_open_human_requests",
                            "outside_steps",
                        ] {
                            if let Some(sub_val) = tray_map.get(sub_key) {
                                let field_bytes = serde_json::to_vec(sub_val)?;
                                if field_bytes.len() < 256 {
                                    continue;
                                }
                                let ref_digest = crate::store::sha256_bytes(&field_bytes);
                                objects.push((
                                    "application/vnd.ap.snap-field+json",
                                    ref_digest.clone(),
                                    field_bytes,
                                ));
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
            let stub = match k.as_str() {
                "work" => json!({
                    "reference": v.get("reference").cloned().unwrap_or(Value::Null)
                }),
                "identity" => json!({
                    "id": v.get("id").cloned().unwrap_or(Value::Null),
                    "active_model": v.get("active_model").cloned().unwrap_or(Value::Null)
                }),
                _ => continue,
            };
            let field_bytes = serde_json::to_vec(v)?;
            if field_bytes.len() < 256 {
                continue;
            }
            let ref_digest = crate::store::sha256_bytes(&field_bytes);
            objects.push((
                "application/vnd.ap.snap-field+json",
                ref_digest.clone(),
                field_bytes,
            ));
            data_refs.insert(k.clone(), Value::String(ref_digest));
            stubs.push((k.clone(), stub));
        }
    }
    if data_refs.is_empty() {
        return Ok(None);
    }
    if let Some(data_map) = root.get_mut("data").and_then(Value::as_object_mut) {
        for (k, stub) in stubs {
            data_map.insert(k, stub);
        }
        for (parent, child) in nested_removals {
            if let Some(tray_map) = data_map.get_mut(&parent).and_then(Value::as_object_mut) {
                tray_map.remove(&child);
            }
        }
    }
    if let Some(obj) = root.as_object_mut() {
        obj.insert("data_refs".into(), Value::Object(data_refs));
    }
    let root_bytes = serde_json::to_vec(&root)?;
    let digest = crate::store::sha256_bytes(&root_bytes);
    objects.push(("application/json", digest.clone(), root_bytes));
    Ok(Some(PreparedPut { digest, objects }))
}

pub(super) fn prepare_put<T: Serialize>(value: &T) -> Result<PreparedPut> {
    let tname = std::any::type_name::<T>();
    if tname == std::any::type_name::<super::context::Snapshot>()
        || tname == std::any::type_name::<&super::context::Snapshot>()
    {
        let root = serde_json::to_value(value)?;
        if let Some(prepared) = split_snapshot_value(root)? {
            return Ok(prepared);
        }
        let raw = serde_json::to_vec(value)?;
        let digest = crate::store::sha256_bytes(&raw);
        return Ok(PreparedPut {
            digest: digest.clone(),
            objects: vec![("application/json", digest, raw)],
        });
    }
    let raw = serde_json::to_vec(value)?;
    if raw.len() >= 1024 && raw.windows(18).any(|w| w == br#""contract_object":"#) {
        if let Ok(root) = serde_json::from_slice::<Value>(&raw) {
            if let Some(prepared) = split_snapshot_value(root)? {
                return Ok(prepared);
            }
        }
    }
    let digest = crate::store::sha256_bytes(&raw);
    Ok(PreparedPut {
        digest: digest.clone(),
        objects: vec![("application/json", digest, raw)],
    })
}

pub(super) fn write_prepared_put(db: &Connection, prepared: &PreparedPut) -> Result<()> {
    for (media, digest, bytes) in &prepared.objects {
        put_prehashed_bytes(db, digest, media, bytes)?;
    }
    Ok(())
}

pub fn put<T: Serialize>(db: &Connection, value: &T) -> Result<String> {
    let prepared = prepare_put(value)?;
    write_prepared_put(db, &prepared)?;
    Ok(prepared.digest)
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
    if arc.len() <= BLOB_CACHE_MAX_ITEM_BYTES {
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

/// Extract only `(persona -> participation_revision)` from a stored snapshot
/// without rehydrating its 140-510 KB `data_refs` or deserializing `Snapshot`.
pub(super) fn snapshot_peer_revisions(
    db: &Connection,
    digest: &str,
) -> Result<std::collections::BTreeMap<String, i64>> {
    #[derive(Deserialize)]
    struct PeerBasisRow {
        #[serde(default)]
        persona: Option<String>,
        #[serde(default)]
        participation: Option<String>,
    }

    let mut stmt = db.prepare_cached(
        "SELECT
             CASE
                 WHEN NOT json_valid(CAST(bytes AS TEXT)) THEN NULL
                 ELSE COALESCE(
                     json_extract(CAST(bytes AS TEXT), '$.data_refs.\"tray_2_commission.peers\"'),
                     json_extract(CAST(bytes AS TEXT), '$.data.tray_2_commission.peers')
                 )
             END
         FROM objects
         WHERE digest = ?1",
    )?;
    let extracted: Option<String> = stmt
        .query_row([digest], |r| r.get(0))
        .optional()?
        .flatten();
    let Some(raw_or_ref) = extracted else {
        return Ok(std::collections::BTreeMap::new());
    };
    let peers: Vec<PeerBasisRow> = if raw_or_ref.trim_start().starts_with('[') {
        serde_json::from_str(&raw_or_ref)?
    } else if super::is_sha256_hex(&raw_or_ref) {
        let bytes = bytes_arc(db, &raw_or_ref)?;
        serde_json::from_slice(&bytes)?
    } else {
        return Ok(std::collections::BTreeMap::new());
    };
    let mut out = std::collections::BTreeMap::new();
    for entry in peers {
        if let (Some(persona), Some(part_ref)) = (entry.persona, entry.participation) {
            if let Some((_, rev_str)) = part_ref.rsplit_once('@') {
                if let Ok(rev) = rev_str.parse::<i64>() {
                    out.insert(persona, rev);
                }
            }
        }
    }
    Ok(out)
}

/// Compare an invocation's retained objects to the record written when the
/// provider completed. Adoption and read-only comparisons share this binding.
#[allow(clippy::too_many_arguments)]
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
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM versions WHERE kind=?1 AND id=?2 AND revision=?3 AND digest=?4 AND invocation=?5)",
    )?;
    Ok(stmt.query_row(params![r.kind, r.id, r.revision, r.digest, call], |row| row.get(0))?)
}

pub fn list(db: &Connection, kind: &str) -> Result<Vec<Record>> {
    let rows = {
        let mut statement =
            db.prepare_cached("SELECT id,revision,digest FROM heads WHERE kind=?1 ORDER BY id")?;
        let collected = statement
            .query_map([kind], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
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
    if kind == "participation" {
        let lower = format!("{work}/");
        let upper = format!("{work}0");
        let refs: Vec<Reference> = {
            let mut query = db.prepare_cached(
                "SELECT id,revision,digest FROM heads WHERE kind='participation' AND id>=?1 AND id<?2 ORDER BY id",
            )?;
            let collected = query
                .query_map(params![&lower, &upper], |row| {
                    Ok(Reference {
                        kind: "participation".into(),
                        id: row.get(0)?,
                        revision: row.get(1)?,
                        digest: row.get(2)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            collected
        };
        let mut records = Vec::with_capacity(refs.len());
        for reference in refs {
            let body: Value = object(db, &reference.digest)?;
            if body["work"] == work {
                records.push(Record { body, reference });
            }
        }
        return Ok(records);
    }
    let refs: Vec<Reference> = {
        let mut query = db.prepare_cached(
            "SELECT h.id,h.revision,h.digest FROM heads h JOIN objects o ON h.digest=o.digest
             WHERE h.kind=?1 AND json_valid(CAST(o.bytes AS TEXT))
               AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.work') END=?2
             ORDER BY h.id",
        )?;
        let collected = query
            .query_map(params![kind, work], |row| {
                Ok(Reference {
                    kind: kind.into(),
                    id: row.get(0)?,
                    revision: row.get(1)?,
                    digest: row.get(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };
    refs.into_iter()
        .map(|reference| {
            Ok(Record {
                body: object(db, &reference.digest)?,
                reference,
            })
        })
        .collect()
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
            "stale {kind}:{id}; expected revision {expected} (current revision is {current_revision}; read {kind}:{id}@{current_revision} or pass base: \"{kind}:{id}@{current_revision}\")"
        )));
    }
    let revision = expected
        .checked_add(1)
        .ok_or_else(|| failure("revision overflow"))?;
    let digest = put(db, value)?;
    {
        let mut stmt = db.prepare_cached(
            "INSERT INTO heads VALUES(?1,?2,?3,?4) ON CONFLICT(kind,id) DO UPDATE SET revision=excluded.revision,digest=excluded.digest",
        )?;
        stmt.execute(params![kind, id, revision, digest])?;
    }
    {
        let mut stmt = db.prepare_cached("INSERT INTO versions VALUES(?1,?2,?3,?4,?5,?6)")?;
        stmt.execute(params![kind, id, revision, digest, invocation, now()])?;
    }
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
    let mut stmt = db.prepare_cached(
        "INSERT INTO events(work,actor,target,kind,digest,invocation,created) VALUES(?1,?2,?3,?4,?5,?6,?7)",
    )?;
    stmt.execute(params![work, actor, target, kind, digest, invocation, now()])?;
    Ok(db.last_insert_rowid())
}

/// Return `true` iff `digest` has an explicit deletion tombstone recorded.
pub fn is_explicitly_deleted(db: &Connection, digest: &str) -> Result<bool> {
    let digest = digest.strip_prefix("object:").unwrap_or(digest).trim();
    if digest.is_empty() {
        return Ok(false);
    }
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM deletion_tombstone WHERE digest = ?1)",
    )?;
    Ok(stmt.query_row([digest], |r| r.get::<_, bool>(0))?)
}
fn first_invitation_seq(db: &Connection, work: &str, actor: &str) -> Result<Option<i64>> {
    let mut stmt = db.prepare_cached(
        "SELECT MIN(seq) FROM events WHERE work = ?1 AND target = ?2 AND kind = 'invitation'",
    )?;
    Ok(stmt.query_row(params![work, actor], |r| r.get(0))?)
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
               AND e.seq > MAX(
                 COALESCE((SELECT MAX(r.seq) FROM events r WHERE r.work = ?1 AND r.target = ?2 AND r.kind = 'invitation'), 0),
                 COALESCE((SELECT MAX(r.seq) FROM events r WHERE r.work = ?1 AND r.target = ?2 AND r.kind = 'persona_retired'), 0),
                 COALESCE((SELECT MAX(r.seq) FROM events r WHERE r.work = ?1 AND r.kind = 'activity_dissolved'), 0)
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
    let first_inv = first_invitation_seq(db, work, actor)?;
    let acceptance_seq = if first_inv.is_some() {
        latest_acceptance_seq(db, work, actor)?
    } else {
        None
    };
    let rows = {
        let mut statement = db.prepare_cached(
            "SELECT e.seq,e.actor,e.target,e.kind,e.digest,e.invocation,e.created
             FROM events e
             WHERE e.work=?1 AND e.target=?3 AND e.seq>?2
             UNION ALL
             SELECT e.seq,e.actor,e.target,e.kind,e.digest,e.invocation,e.created
             FROM events e
             WHERE ?4 IS NOT NULL AND ?3<>'*' AND e.work=?1 AND e.target='*' AND e.seq>?2 AND e.seq>=?4
               AND (e.kind IN ('requirements_amended','activity_dissolved','activity_reopened','invitation_response')
                    OR (?5 IS NOT NULL AND e.seq>=?5))
             ORDER BY 1",
        )?;
        let collected = statement
            .query_map(params![work, after, actor, first_inv, acceptance_seq], |r| {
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
        collected
    };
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

pub(super) fn is_runtime_bookkeeping_kind(kind: &str) -> bool {
    matches!(
        kind,
        "appraisal_selected"
            | "decision_rejected"
            | "control_changed"
            | "configuration_changed"
            | "persona_retired"
            | "operator_render"
            | "inference_recovery_scheduled"
            | "provider_failure"
            | "provider_failover"
            | "context_recovery_scheduled"
            | "output_recovery_scheduled"
            | "character_input_unverified"
            | "runner_failure"
            | "activity_execution_ended"
            | "model_changed"
            | "workspace_connection_changed"
            | "initialization_note"
    )
}

/// High-priority inbox events that always wake a `Continuation::Wait` regardless of
/// narrowed `on_events` / `on_peer_publication` / `on_peer_settled` filters.
/// External operator `user_message` events (`!has_invocation`) wake whether addressed
/// directly (`target == actor`) or broadcast (`target == '*'`), because
/// `matching_event_inner` and `peer_wait.rs` already pre-filter `target == '*'` to
/// accepted participants (`seq >= acceptance_seq`) and `Continuation::Stop` never
/// enters `wait_signal`.
pub(super) fn is_high_priority_wait_event(
    kind: &str,
    direct_to_actor: bool,
    has_invocation: bool,
) -> bool {
    match kind {
        "explicit_resume" | "uncertain_effect" | "recovered_invocation" => direct_to_actor,
        "delegated_consultation" | "delegated_task_completed" => {
            direct_to_actor && !has_invocation
        }
        "requirements_amended" | "user_acceptance" => true,
        "user_message" => !has_invocation,
        _ => false,
    }
}

pub(super) fn is_known_wait_event_filter(kind: &str) -> bool {
    matches!(
        kind,
        "user_message"
            | "peer_message"
            | "message"
            | "reply"
            | "room_update"
            | "coordination"
            | "delivery"
            | "result_delivery"
            | "package_review"
            | "result_review"
            | "outcome_changed"
            | "agreement_proposed"
            | "agreement_response"
            | "agreement"
            | "handoff_offered"
            | "handoff_resolved"
            | "responsibility_accepted"
            | "participation_left"
            | "peer_paused"
            | "tool_result"
            | "user_acceptance"
            | "requirements_amended"
            | "human_request_progress"
            | "asset_feedback"
            | "contribution_proposal"
            | "delivery_check"
            | "request_reply"
            | "request_delivery"
            | "request_joined"
            | "request_declined"
            | "request_left"
            | "request_status"
            | "request_return"
            | "requester_message"
            | "requester_review"
            | "explicit_resume"
            | "activity_reopened"
            | "activity_dissolved"
            | "human_role_changed"
            | "commitment_changed"
            | "invitation"
            | "invitation_response"
            | "delegated_consultation"
            | "delegated_task_completed"
            | "uncertain_effect"
            | "recovered_invocation"
    )
}

/// Both the scheduler and the local inspector use this read. Do not consume an
/// event, lift a hold, or include a deadline in the arrival check.
pub fn wait_signal(db: &Connection, part: &super::protocol::Participation) -> Result<Option<WaitSignal>> {
    if part.declined || part.departure.is_some() || part.closed_by_activity.is_some() {
        return Ok(None);
    }
    let super::protocol::Continuation::Wait { on_events, on_peer_settled, on_peer_publication, .. } = &part.continuation else { return Ok(None) };
    // Only a completely unfiltered wait defaults to any inbox arrival.
    // High-priority overrides (explicit operator overrides, human messages (direct
    // or broadcast), operator delivery acceptances, Lane C crash recovery notices)
    // and completed async outbox tool results are checked in the same single scan
    // so narrowed on_events / on_peer_publication / on_peer_settled waits never
    // strand a persona. Continuation::Stop never reaches wait_signal and remains
    // asleep.
    let check_inbox = !on_events.is_empty() || (on_peer_settled.is_empty() && on_peer_publication.is_empty());
    if let Some(event) = matching_event_inner(
        db,
        &part.work,
        &part.persona,
        part.cursor,
        check_inbox,
        on_events,
        true,
    )? {
        return Ok(Some(WaitSignal::Inbox { event }));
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

pub fn has_arrival(db: &Connection, work: &str, actor: &str, after: i64, kinds: &[String]) -> Result<bool> {
    Ok(matching_event_inner(db, work, actor, after, true, kinds, false)?.is_some())
}

pub(super) fn has_high_priority_arrival(
    db: &Connection,
    work: &str,
    actor: &str,
    after: i64,
) -> Result<bool> {
    Ok(matching_event_inner(db, work, actor, after, false, &[] as &[&str], true)?.is_some())
}

fn matching_event_inner<S: AsRef<str>>(
    db: &Connection,
    work: &str,
    actor: &str,
    after: i64,
    check_inbox: bool,
    kinds: &[S],
    include_high_priority: bool,
) -> Result<Option<i64>> {
    if !check_inbox && !include_high_priority {
        return Ok(None);
    }
    let specific = check_inbox && kinds.iter().any(|k| k.as_ref().starts_with("human_request:"));
    let first_inv = first_invitation_seq(db, work, actor)?;
    let acceptance_seq = if first_inv.is_some() {
        latest_acceptance_seq(db, work, actor)?
    } else {
        None
    };
    let mut query = db.prepare_cached(
        "SELECT e.kind, e.actor, e.target, e.invocation,
        CASE WHEN e.kind='tool_result' AND e.invocation IS NOT NULL AND e.actor=?3
        THEN EXISTS(SELECT 1 FROM outbox o WHERE o.invocation=e.invocation AND o.state IN ('completed','superseded')
            AND o.id=(SELECT CASE WHEN json_valid(CAST(bytes AS TEXT)) THEN json_extract(CAST(bytes AS TEXT),'$.effect') END FROM objects WHERE digest=e.digest))
        ELSE 0 END,
        CASE WHEN ?4 AND e.invocation IS NULL AND e.target=?3 AND e.kind IN ('user_message','human_request_progress')
        THEN (SELECT CASE WHEN json_valid(CAST(bytes AS TEXT)) THEN json_extract(CAST(bytes AS TEXT),'$.human_request') END FROM objects WHERE digest=e.digest) END,
        e.seq,
        e.digest
        FROM (
            SELECT seq, actor, target, kind, digest, invocation
            FROM events
            WHERE work=?1 AND target=?3 AND seq>?2
            UNION ALL
            SELECT seq, actor, target, kind, digest, invocation
            FROM events
            WHERE ?5 IS NOT NULL AND ?3<>'*' AND work=?1 AND target='*' AND seq>?2 AND seq>=?5
              AND (kind IN ('requirements_amended','activity_dissolved','activity_reopened','invitation_response')
                   OR (?6 IS NOT NULL AND seq>=?6))
        ) e
        ORDER BY e.seq ASC",
    )?;
    let mut rows = query.query(params![work, after, actor, specific, first_inv, acceptance_seq])?;
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let event_actor: String = row.get(1)?;
        let target: String = row.get(2)?;
        let event_invocation: Option<String> = row.get(3)?;
        let async_outbox_result: bool = row.get(4)?;
        let report: Option<String> = row.get(5)?;
        let seq: i64 = row.get(6)?;
        let digest: String = row.get(7)?;
        let is_cross_work_return = matches!(
            kind.as_str(),
            "request_reply"
                | "request_delivery"
                | "request_joined"
                | "request_declined"
                | "request_left"
                | "requester_message"
                | "requester_review"
        );
        // Prevent any same-work persona-authored self-event from self-waking,
        // while still waking on asynchronous outbox completions, cross-work
        // return/requester exchanges, and external events.
        if event_invocation.is_some()
            && event_actor == actor
            && !is_cross_work_return
            && !(kind == "tool_result" && async_outbox_result)
        {
            continue;
        }
        if include_high_priority
            && (is_high_priority_wait_event(
                kind.as_str(),
                target == actor,
                event_invocation.is_some(),
            ) || (async_outbox_result && target == actor))
        {
            return Ok(Some(seq));
        }
        if !check_inbox {
            continue;
        }
        if report.is_some_and(|handle| {
            kinds
                .iter()
                .any(|k| super::human_requests::newer_report(k.as_ref(), &handle))
        }) {
            return Ok(Some(seq));
        }
        // Restrict `"peer_message"` and `"result_review"` matching on `package_review`
        // strictly to direct `target == actor` events or broadcast reviews targeting the
        // delivery owner / reviewed artifact author (never waking unrelated bystanders).
        let targeted_package_review = event_actor != actor
            && kind == "package_review"
            && (target == actor
                || (target == "*"
                    && kinds
                        .iter()
                        .any(|k| matches!(k.as_ref(), "peer_message" | "result_review"))
                    && package_review_targets_actor(db, &digest, actor)));
        let incoming_peer_message = event_actor != actor
            && (target == actor || targeted_package_review)
            && is_direct_peer_message_kind(kind.as_str());
        // Opt-in `"room_update"` / `"coordination"` category for substantive peer
        // milestones/coordination without waking on join/commitment chatter or
        // requiring unfiltered `on_events: []`.
        let incoming_room_update = (event_actor != actor || event_invocation.is_none())
            && (target == actor || target == "*")
            && is_room_coordination_kind(kind.as_str());
        if (kinds.is_empty() && !is_runtime_bookkeeping_kind(kind.as_str()))
            || kinds.iter().any(|requested| {
                wait_event_matches(
                    requested.as_ref(),
                    kind.as_str(),
                    incoming_peer_message,
                    incoming_room_update,
                    targeted_package_review,
                )
            })
        {
            return Ok(Some(seq));
        }
    }
    Ok(None)
}

fn package_review_targets_actor(db: &Connection, digest: &str, actor: &str) -> bool {
    let Ok(notice) = object::<Value>(db, digest) else {
        return false;
    };
    let Some(reference) = notice["reference"].as_str() else {
        return false;
    };
    let Ok(review) = exact(db, reference) else {
        return false;
    };
    if review.reference.kind != "package_review" {
        return false;
    }
    let subject = &review.body["subject"];
    if let Some(delivery_ref) = subject["delivery"].as_str() {
        if let Ok(delivery) = exact(db, delivery_ref) {
            if delivery.reference.kind == "delivery"
                && delivery.body["owner"].as_str() == Some(actor)
            {
                return true;
            }
        }
    }
    subject["members"].as_object().is_some_and(|members| {
        members
            .values()
            .any(|member| member["content_author"].as_str() == Some(actor))
    })
}

pub(super) fn is_direct_peer_message_kind(kind: &str) -> bool {
    matches!(
        kind,
        "message"
            | "reply"
            | "handoff_offered"
            | "contribution_proposal"
            | "asset_feedback"
            | "package_review"
            | "request_reply"
            | "request_delivery"
            | "requester_message"
            | "requester_review"
            | "request_declined"
            | "request_left"
    )
}

pub(super) fn is_room_coordination_kind(kind: &str) -> bool {
    matches!(
        kind,
        "delivery"
            | "package_review"
            | "delivery_check"
            | "user_acceptance"
            | "outcome_changed"
            | "agreement_proposed"
            | "agreement_response"
            | "handoff_offered"
            | "handoff_resolved"
            | "responsibility_accepted"
            | "participation_left"
            | "peer_paused"
    )
}

pub(super) fn wait_event_matches(
    requested: &str,
    kind: &str,
    incoming_peer_message: bool,
    incoming_room_update: bool,
    targeted_package_review: bool,
) -> bool {
    if requested == kind {
        return true;
    }
    match requested {
        "peer_message" => incoming_peer_message,
        "room_update" | "coordination" => incoming_room_update,
        "agreement" => matches!(kind, "agreement_proposed" | "agreement_response"),
        "result_review" => targeted_package_review,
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
    let ended: Option<(i64, Option<String>)> = {
        let mut stmt = db.prepare_cached(
            "SELECT h.revision, CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.last_dissolution') END
             FROM heads h JOIN objects o ON o.digest=h.digest WHERE h.kind='work' AND h.id=?1
             AND json_valid(CAST(o.bytes AS TEXT))
             AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT),'$.phase') END='dissolved'",
        )?;
        stmt.query_row([work], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
    };
    if let Some((revision, dissolution)) = ended {
        return Ok(Some(json!({"scope":format!("work:{work}"),"state":"dissolved","revision":revision,"dissolution":dissolution})));
    }
    let work_scope = format!("work:{work}");
    let actor_scope = format!("persona:{actor}");
    let mut stmt = db.prepare_cached(
        "SELECT scope, state, revision, reason FROM controls
         WHERE scope IN ('global', ?1, ?2) AND state != 'running'",
    )?;
    let rows = stmt
        .query_map(params![&work_scope, &actor_scope], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for preferred in ["global", work_scope.as_str(), actor_scope.as_str()] {
        if let Some((scope, state, revision, reason)) =
            rows.iter().find(|(s, _, _, _)| s == preferred)
        {
            return Ok(Some(json!({
                "scope": scope,
                "state": state,
                "revision": revision,
                "reason": reason
            })));
        }
    }
    Ok(None)
}

pub fn control_versions(db: &Connection, work: &str, actor: &str) -> Result<Value> {
    let work_scope = format!("work:{work}");
    let actor_scope = format!("persona:{actor}");
    let mut revisions = serde_json::Map::new();
    revisions.insert("global".into(), json!(0i64));
    revisions.insert(work_scope.clone(), json!(0i64));
    revisions.insert(actor_scope.clone(), json!(0i64));
    let mut stmt = db.prepare_cached(
        "SELECT scope, revision FROM controls WHERE scope IN ('global', ?1, ?2)",
    )?;
    let mut rows = stmt.query(params![&work_scope, &actor_scope])?;
    while let Some(row) = rows.next()? {
        let scope: String = row.get(0)?;
        let revision: i64 = row.get(1)?;
        revisions.insert(scope, json!(revision));
    }
    Ok(Value::Object(revisions))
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_author: Option<String>,
}

fn workspace_file_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceFileHead> {
    let bytes = r.get::<_, i64>(2)?;
    let bytes = usize::try_from(bytes).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Integer, Box::new(e))
    })?;
    Ok(WorkspaceFileHead {
        path: r.get(0)?,
        sha256: r.get(1)?,
        bytes,
        author: r.get(3)?,
        work: r.get(4)?,
        invocation: r.get(5)?,
        operation: r.get(6)?,
        outbox_id: r.get(7)?,
        updated: r.get(8)?,
        pending_author: r.get(9)?,
    })
}

pub fn get_workspace_file(db: &Connection, path: &str) -> Result<Option<WorkspaceFileHead>> {
    let mut stmt = db.prepare_cached(
        "SELECT path, sha256, bytes, author, work, invocation, operation, outbox_id, updated, pending_author
         FROM workspace_files
         WHERE path = ?1",
    )?;
    Ok(stmt.query_row([path], workspace_file_from_row).optional()?)
}

pub fn upsert_workspace_file(db: &Connection, head: &WorkspaceFileHead) -> Result<()> {
    let bytes = i64::try_from(head.bytes)?;
    let (pending_author, pending_work, pending_invocation, pending_operation) =
        if head.outbox_id.is_some() {
            (
                Some(head.pending_author.as_deref().unwrap_or(head.author.as_str())),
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
    Ok(())
}

pub fn clear_workspace_file_outbox(
    db: &Connection,
    path: &str,
    outbox_id: &str,
    final_sha256: Option<(&str, usize)>,
    now: i64,
) -> Result<()> {
    match final_sha256 {
        Some((sha256, bytes)) => {
            let bytes = i64::try_from(bytes)?;
            let mut stmt = db.prepare_cached(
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
            )?;
            stmt.execute(params![path, outbox_id, sha256, bytes, now])?;
        }
        None => {
            let mut del = db.prepare_cached(
                "DELETE FROM workspace_files
                 WHERE path = ?1 AND outbox_id = ?2 AND sha256 = ''",
            )?;
            del.execute(params![path, outbox_id])?;
            let mut stmt = db.prepare_cached(
                "UPDATE workspace_files
                 SET outbox_id = NULL,
                     pending_author = NULL,
                     pending_work = NULL,
                     pending_invocation = NULL,
                     pending_operation = NULL,
                     updated = ?3
                 WHERE path = ?1 AND outbox_id = ?2",
            )?;
            stmt.execute(params![path, outbox_id, now])?;
        }
    }
    Ok(())
}

pub fn clear_outbox_claims_for(db: &Connection, outbox_id: &str) -> Result<()> {
    let mut del = db.prepare_cached(
        "DELETE FROM workspace_files WHERE outbox_id = ?1 AND sha256 = ''",
    )?;
    del.execute([outbox_id])?;
    let mut stmt = db.prepare_cached(
        "UPDATE workspace_files
         SET outbox_id = NULL,
             pending_author = NULL,
             pending_work = NULL,
             pending_invocation = NULL,
             pending_operation = NULL
         WHERE outbox_id = ?1",
    )?;
    stmt.execute([outbox_id])?;
    Ok(())
}

/// List tracked workspace files belonging to `work` plus any file with an active
/// in-flight outbox claim (ordered newest-first for deterministic capping).
pub fn list_workspace_files_for_work(
    db: &Connection,
    work: &str,
) -> Result<Vec<WorkspaceFileHead>> {
    let mut stmt = db.prepare_cached(
        "SELECT path, sha256, bytes, author, work, invocation, operation, outbox_id, updated, pending_author
         FROM workspace_files
         WHERE work = ?1
         UNION
         SELECT path, sha256, bytes, author, work, invocation, operation, outbox_id, updated, pending_author
         FROM workspace_files
         WHERE outbox_id IS NOT NULL
         ORDER BY updated DESC, path ASC",
    )?;
    let rows = stmt
        .query_map([work], workspace_file_from_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Count tracked workspace files belonging solely to other works (without
/// active outbox claims) so snapshots can emit a compact manifest pointer
/// instead of hashing and listing historical works' files on every turn.
pub fn other_works_workspace_file_summary(
    db: &Connection,
    work: &str,
) -> Result<(usize, usize)> {
    let mut stmt = db.prepare_cached(
        "SELECT COUNT(*), COUNT(DISTINCT work)
         FROM workspace_files
         WHERE work != ?1 AND outbox_id IS NULL",
    )?;
    let (files, works): (i64, i64) =
        stmt.query_row([work], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok((
        usize::try_from(files).unwrap_or(0),
        usize::try_from(works).unwrap_or(0),
    ))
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

pub(super) fn get_web_cache_any(
    db: &Connection,
    work: &str,
    kind: &str,
    cache_keys: &[String],
    min_stored_at: i64,
) -> Result<Option<WebCacheEntry>> {
    if cache_keys.is_empty() {
        return Ok(None);
    }
    if cache_keys.len() == 1 {
        return get_web_cache(db, work, kind, &cache_keys[0], min_stored_at);
    }
    let mut best: Option<WebCacheEntry> = None;
    for chunk in cache_keys.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT work, kind, cache_key, receipt_digest, actor, stored_at
             FROM web_cache
             WHERE work = ? AND kind = ? AND stored_at >= ? AND cache_key IN ({placeholders})
             ORDER BY stored_at DESC
             LIMIT 1"
        );
        let mut bind_params: Vec<rusqlite::types::Value> = Vec::with_capacity(3 + chunk.len());
        bind_params.push(rusqlite::types::Value::Text(work.to_owned()));
        bind_params.push(rusqlite::types::Value::Text(kind.to_owned()));
        bind_params.push(rusqlite::types::Value::Integer(min_stored_at));
        for key in chunk {
            bind_params.push(rusqlite::types::Value::Text(key.clone()));
        }
        let mut stmt = db.prepare(&sql)?;
        let row = stmt
            .query_row(rusqlite::params_from_iter(bind_params), |r| {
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
        if let Some(entry) = row {
            if best
                .as_ref()
                .is_none_or(|cur| entry.stored_at > cur.stored_at)
            {
                best = Some(entry);
            }
        }
    }
    Ok(best)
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
#[allow(clippy::too_many_arguments)]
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
               AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.work') END = ?1
               AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.subject.delivery') END IS NULL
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
           AND CASE WHEN json_valid(CAST(o.bytes AS TEXT)) THEN json_extract(CAST(o.bytes AS TEXT), '$.work') END = ?1",
    )?;
    let rowid: Option<i64> = stmt.query_row([work], |r| r.get(0))?;
    Ok(rowid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::protocol::{Continuation, Participation};

    fn waiting_participation(
        work: &str,
        persona: &str,
        cursor: i64,
        on_events: &[&str],
    ) -> Participation {
        Participation {
            persona: persona.to_owned(),
            work: work.to_owned(),
            accepted: true,
            declined: false,
            departure: None,
            closed_by_activity: None,
            continuation: Continuation::Wait {
                reason: "waiting".to_owned(),
                wake_at_unix: None,
                on_events: on_events.iter().map(|s| (*s).to_owned()).collect(),
                on_peer_settled: Vec::new(),
                on_peer_publication: Vec::new(),
            },
            peer_request_cursors: std::collections::BTreeMap::new(),
            peer_publication_bases: std::collections::BTreeMap::new(),
            pending_resume: None,
            cursor,
            turn: 1,
            context: Vec::new(),
            tools: Vec::new(),
            last_judgment: None,
            last_evaluation: None,
            appraisal_use: None,
        }
    }

    fn enroll_participant(db: &Connection, work: &str, actor: &str) -> i64 {
        event(db, work, "operator", actor, "invitation", &json!({}), None).expect("invite");
        event(
            db,
            work,
            actor,
            "*",
            "invitation_response",
            &json!({"accept": true}),
            Some(&format!("inv-join-{actor}")),
        )
        .expect("accept")
    }

    #[test]
    fn package_review_wakes_delivery_owner_and_artifact_author_only_not_bystander_or_reviewer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path(), |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let c_alice = enroll_participant(db, "w1", "alice");
        let c_bob = enroll_participant(db, "w1", "bob");
        let c_carol = enroll_participant(db, "w1", "carol");
        let c_dave = enroll_participant(db, "w1", "dave");
        let cursor = c_alice.max(c_bob).max(c_carol).max(c_dave);

        let blob = put(db, &json!({"content": "report"})).expect("blob");
        write(
            db,
            "asset",
            "a-1",
            0,
            &json!({
                "work": "w1",
                "path": "reports/out.md",
                "blob": blob,
                "last_content_author": "bob"
            }),
            Some("inv-bob-1"),
        )
        .expect("asset");
        write(
            db,
            "delivery",
            "d-1",
            0,
            &json!({
                "work": "w1",
                "owner": "alice",
                "title": "Draft",
                "artifacts": ["asset:a-1@1"]
            }),
            Some("inv-alice-1"),
        )
        .expect("delivery");
        write(
            db,
            "package_review",
            "r-1",
            0,
            &json!({
                "reference": "package_review:r-1@1",
                "work": "w1",
                "author": "carol",
                "author_kind": "persona",
                "subject": {
                    "delivery": "delivery:d-1@1",
                    "members": {
                        "reports/out.md": {
                            "reference": "asset:a-1@1",
                            "content": format!("object:{blob}"),
                            "content_author": "bob"
                        }
                    }
                },
                "criterion": "correctness",
                "finding": "missing edge case",
                "verdict": "concern"
            }),
            Some("inv-carol-1"),
        )
        .expect("review");
        let review_seq = event(
            db,
            "w1",
            "carol",
            "*",
            "package_review",
            &json!({
                "reference": "package_review:r-1@1",
                "criterion": "correctness",
                "verdict": "concern"
            }),
            Some("inv-carol-1"),
        )
        .expect("review event");

        // Delivery owner (alice) wakes on peer_message.
        let alice_wait = waiting_participation("w1", "alice", cursor, &["peer_message", "user_message"]);
        assert!(
            matches!(wait_signal(db, &alice_wait).expect("alice"), Some(WaitSignal::Inbox { event }) if event == review_seq),
            "delivery owner must wake on peer_message for package_review"
        );

        // Reviewed artifact content_author (bob) wakes on peer_message.
        let bob_wait = waiting_participation("w1", "bob", cursor, &["peer_message", "user_message"]);
        assert!(
            matches!(wait_signal(db, &bob_wait).expect("bob"), Some(WaitSignal::Inbox { event }) if event == review_seq),
            "artifact content_author must wake on peer_message for package_review"
        );

        // Bystander (dave) stays asleep on peer_message.
        let dave_peer_wait =
            waiting_participation("w1", "dave", cursor, &["peer_message", "user_message"]);
        assert!(
            wait_signal(db, &dave_peer_wait).expect("dave peer_message").is_none(),
            "bystander must stay asleep on peer_message for unrelated package_review"
        );

        // Bystander (dave) DOES wake when explicitly opting into room_update or package_review.
        let dave_room_wait = waiting_participation("w1", "dave", cursor, &["room_update"]);
        assert!(
            matches!(wait_signal(db, &dave_room_wait).expect("dave room_update"), Some(WaitSignal::Inbox { event }) if event == review_seq),
            "bystander opting into room_update should wake on package_review"
        );

        // Reviewer (carol) never self-wakes, even on explicit package_review or unfiltered wait.
        for filters in [&["peer_message"][..], &["package_review"][..], &[][..]] {
            let carol_wait = waiting_participation("w1", "carol", cursor, filters);
            assert!(
                wait_signal(db, &carol_wait).expect("carol").is_none(),
                "reviewer must never self-wake on own package_review (filters={filters:?})"
            );
        }
    }

    #[test]
    fn result_review_wait_wakes_delivery_owner_and_artifact_author_only_not_bystander() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path(), |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let c_alice = enroll_participant(db, "w1", "alice");
        let c_bob = enroll_participant(db, "w1", "bob");
        let c_carol = enroll_participant(db, "w1", "carol");
        let c_dave = enroll_participant(db, "w1", "dave");
        let cursor = c_alice.max(c_bob).max(c_carol).max(c_dave);

        let blob = put(db, &json!({"content": "report"})).expect("blob");
        write(
            db,
            "asset",
            "a-1",
            0,
            &json!({
                "work": "w1",
                "path": "reports/out.md",
                "blob": blob,
                "last_content_author": "bob"
            }),
            Some("inv-bob-1"),
        )
        .expect("asset");
        write(
            db,
            "delivery",
            "d-1",
            0,
            &json!({
                "work": "w1",
                "owner": "alice",
                "title": "Draft",
                "artifacts": ["asset:a-1@1"]
            }),
            Some("inv-alice-1"),
        )
        .expect("delivery");
        write(
            db,
            "package_review",
            "r-1",
            0,
            &json!({
                "reference": "package_review:r-1@1",
                "work": "w1",
                "author": "carol",
                "author_kind": "persona",
                "subject": {
                    "delivery": "delivery:d-1@1",
                    "members": {
                        "reports/out.md": {
                            "reference": "asset:a-1@1",
                            "content": format!("object:{blob}"),
                            "content_author": "bob"
                        }
                    }
                },
                "criterion": "correctness",
                "finding": "missing edge case",
                "verdict": "concern"
            }),
            Some("inv-carol-1"),
        )
        .expect("review");
        let review_seq = event(
            db,
            "w1",
            "carol",
            "*",
            "package_review",
            &json!({
                "reference": "package_review:r-1@1",
                "criterion": "correctness",
                "verdict": "concern"
            }),
            Some("inv-carol-1"),
        )
        .expect("review event");

        // Delivery owner (alice) and reviewed artifact author (bob) wake on result_review
        // and on the default reachable wait filter set.
        for actor in ["alice", "bob"] {
            for filters in [
                &["result_review"][..],
                &["user_message", "peer_message", "delivery", "result_review"][..],
            ] {
                let wait = waiting_participation("w1", actor, cursor, filters);
                assert!(
                    matches!(wait_signal(db, &wait).expect(actor), Some(WaitSignal::Inbox { event }) if event == review_seq),
                    "{actor} must wake on result_review (filters={filters:?})"
                );
            }
        }

        // Unrelated bystander (dave) stays asleep on result_review and default reachable wait.
        for filters in [
            &["result_review"][..],
            &["user_message", "peer_message", "delivery", "result_review"][..],
        ] {
            let dave_wait = waiting_participation("w1", "dave", cursor, filters);
            assert!(
                wait_signal(db, &dave_wait).expect("dave result_review").is_none(),
                "bystander must stay asleep on result_review (filters={filters:?})"
            );
        }

        // Explicit package_review (and room_update) still wakes opt-in coordinators/bystanders.
        for filters in [&["package_review"][..], &["room_update"][..]] {
            let dave_opt_in = waiting_participation("w1", "dave", cursor, filters);
            assert!(
                matches!(wait_signal(db, &dave_opt_in).expect("dave opt-in"), Some(WaitSignal::Inbox { event }) if event == review_seq),
                "explicit opt-in filter {filters:?} must still wake on package_review"
            );
        }

        // Reviewer (carol) never self-wakes on result_review.
        let carol_wait = waiting_participation("w1", "carol", cursor, &["result_review"]);
        assert!(
            wait_signal(db, &carol_wait).expect("carol result_review").is_none(),
            "reviewer must never self-wake on result_review"
        );
    }

    #[test]
    fn self_authored_same_work_events_never_self_wake_but_cross_work_return_and_outbox_do() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path(), |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let cursor = enroll_participant(db, "w1", "alice");

        // Self-authored broadcast/direct events from earlier or current invocations must not self-wake.
        event(
            db,
            "w1",
            "alice",
            "*",
            "delivery",
            &json!({"reference": "delivery:d-1@1"}),
            Some("inv-alice-old"),
        )
        .expect("self delivery");
        event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"operation": "op1", "tool": "asset.save", "result": "ok"}),
            Some("inv-alice-old"),
        )
        .expect("sync tool_result");

        for filters in [&[][..], &["delivery"][..], &["room_update"][..], &["tool_result"][..]] {
            let wait = waiting_participation("w1", "alice", cursor, filters);
            assert!(
                wait_signal(db, &wait).expect("no self wake").is_none(),
                "self-authored same-work events must not self-wake (filters={filters:?})"
            );
        }

        // Cross-work return event (e.g. request_reply) DOES wake even if actor == target.
        let reply_seq = event(
            db,
            "w1",
            "alice",
            "alice",
            "request_reply",
            &json!({"request": "work:child@1", "text": "done"}),
            Some("inv-child-1"),
        )
        .expect("cross-work return");
        let return_wait = waiting_participation("w1", "alice", cursor, &["request_return"]);
        assert!(
            matches!(wait_signal(db, &return_wait).expect("cross-work"), Some(WaitSignal::Inbox { event }) if event == reply_seq),
            "cross-work return event must still wake waiting actor"
        );

        // Async outbox completion DOES wake even with narrowed filters.
        let snap_digest = put(db, &json!({"work": "w1"})).expect("snap");
        let op_digest = put(db, &json!({"id": "op2", "tool": "web.fetch", "input": {}})).expect("op");
        let res_digest = put(db, &json!({"ok": true})).expect("res");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,created,updated) VALUES('inv-alice-2','w1','alice','accepted',?1,1,1)",
            params![snap_digest],
        )
        .expect("invocation");
        db.execute(
            "INSERT INTO outbox(id,invocation,ordinal,work,actor,operation,state,result) VALUES('eff-1','inv-alice-2',0,'w1','alice',?1,'completed',?2)",
            params![op_digest, res_digest],
        )
        .expect("outbox");
        let outbox_seq = event(
            db,
            "w1",
            "alice",
            "alice",
            "tool_result",
            &json!({"effect": "eff-1", "operation": "op2", "tool": "web.fetch"}),
            Some("inv-alice-2"),
        )
        .expect("outbox tool_result");
        let outbox_wait = waiting_participation("w1", "alice", reply_seq, &["peer_message"]);
        assert!(
            matches!(wait_signal(db, &outbox_wait).expect("outbox"), Some(WaitSignal::Inbox { event }) if event == outbox_seq),
            "completed async outbox tool_result must wake waiting actor"
        );
    }

    #[test]
    fn peer_paused_wakes_room_update_waiters_and_get_web_cache_any_returns_newest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path(), |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let c_alice = enroll_participant(db, "w1", "alice");
        let c_bob = enroll_participant(db, "w1", "bob");
        let cursor = c_alice.max(c_bob);

        let paused_seq = event(
            db,
            "w1",
            "bob",
            "*",
            "peer_paused",
            &json!({"persona": "bob", "reason": "provider error"}),
            None,
        )
        .expect("peer_paused event");

        let alice_room_wait = waiting_participation("w1", "alice", cursor, &["room_update"]);
        assert!(
            matches!(wait_signal(db, &alice_room_wait).expect("room_update"), Some(WaitSignal::Inbox { event }) if event == paused_seq),
            "peer_paused must wake waiting teammates listening on room_update"
        );

        // Multi-key web cache lookup: empty returns None, returns newest matching entry >= min_stored_at.
        assert_eq!(
            get_web_cache_any(db, "w1", "web.browse", &[], 0).expect("empty"),
            None
        );
        put_web_cache(db, "w1", "web.browse", "https://example.com/", "digest-old", "alice", 100)
            .expect("put old");
        put_web_cache(db, "w1", "web.browse", "https://example.com", "digest-new", "bob", 250)
            .expect("put new");
        put_web_cache(db, "w2", "web.browse", "https://example.com", "digest-other-work", "carol", 999)
            .expect("put other work");
        put_web_cache(db, "w1", "web.fetch", "https://example.com", "digest-other-kind", "carol", 999)
            .expect("put other kind");

        let keys = vec![
            "https://example.com/".to_owned(),
            "https://example.com".to_owned(),
        ];
        let hit = get_web_cache_any(db, "w1", "web.browse", &keys, 50)
            .expect("hit")
            .expect("some entry");
        assert_eq!(hit.receipt_digest, "digest-new");
        assert_eq!(hit.stored_at, 250);
        assert_eq!(hit.actor, "bob");

        assert_eq!(
            get_web_cache_any(db, "w1", "web.browse", &keys, 300).expect("stale"),
            None
        );
    }

    #[test]
    fn open_lightweight_sets_bounded_pragmas_and_blob_cache_skips_oversized_items() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _created = Store::create(dir.path(), |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let lw = Store::open_lightweight(dir.path()).expect("open lightweight");
        let cache_size: i64 = lw
            .db
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .expect("cache_size");
        let mmap_size: i64 = lw
            .db
            .query_row("PRAGMA mmap_size", [], |r| r.get(0))
            .expect("mmap_size");
        assert_eq!(cache_size, -4096);
        assert_eq!(mmap_size, 0);

        let small = vec![b's'; 1024];
        let small_digest = put_bytes(&lw.db, "application/octet-stream", &small).expect("put small");
        {
            let mut shard = blob_cache_shard(&small_digest)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(shard.get(&small_digest).is_some());
        }

        let large = vec![b'L'; BLOB_CACHE_MAX_ITEM_BYTES + 1];
        let large_digest = put_bytes(&lw.db, "application/octet-stream", &large).expect("put large");
        {
            let mut shard = blob_cache_shard(&large_digest)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(shard.get(&large_digest).is_none());
        }
        let read_back = bytes_arc(&lw.db, &large_digest).expect("read large");
        assert_eq!(read_back.len(), large.len());
        {
            let mut shard = blob_cache_shard(&large_digest)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert!(shard.get(&large_digest).is_none());
        }
    }

    #[test]
    fn provider_failover_is_runtime_bookkeeping_and_does_not_wake_unfiltered_wait() {
        assert!(is_runtime_bookkeeping_kind("provider_failover"));

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path(), |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        let cursor = enroll_participant(db, "w1", "alice");
        event(
            db,
            "w1",
            "runtime",
            "*",
            "provider_failover",
            &json!({"target_surface": "acp", "failover_reason": "rate_limit"}),
            None,
        )
        .expect("provider_failover event");

        let unfiltered = waiting_participation("w1", "alice", cursor, &[]);
        assert!(
            wait_signal(db, &unfiltered)
                .expect("wait_signal")
                .is_none(),
            "provider_failover bookkeeping broadcast must not wake unfiltered on_events:[] waiters"
        );
    }

    #[test]
    fn sqlite_uri_escapes_special_chars_and_opens_special_path_db() {
        let special = Path::new("/tmp/dir with spaces/a?b#c%20/neural.sqlite");
        let uri = sqlite_uri(special, "immutable=1");
        assert_eq!(
            uri,
            "file:/tmp/dir%20with%20spaces/a%3Fb%23c%2520/neural.sqlite?immutable=1"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        let nested = dir.path().join("space dir?q#frag%20end");
        #[cfg(not(unix))]
        let nested = dir.path().join("space dir#frag%20end");
        std::fs::create_dir_all(&nested).expect("mkdir");
        let store = Store::create(&nested, |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store in special path");
        store.checkpoint_truncate().expect("checkpoint");
        drop(store);

        let db_path = nested.join("neural.sqlite");
        assert!(
            !has_live_wal_sidecar(&db_path),
            "cleanly closed checkpointed DB must have no live WAL sidecar"
        );
        let inspected = open_inspection(&nested).expect("open_inspection on special path");
        assert!(head(&inspected, "work", "w1").expect("head").is_some());

        let direct_uri = sqlite_uri(&db_path, "mode=ro");
        let uri_conn = Connection::open_with_flags(
            direct_uri,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .expect("open via escaped URI");
        assert!(head(&uri_conn, "work", "w1").expect("uri head").is_some());
    }

    #[test]
    fn open_inspection_never_falls_back_to_immutable_on_busy_or_live_wal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path(), |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db_path = store.root.join("neural.sqlite");
        // Live WAL store has active -shm (and -wal after writes).
        write(&store.db, "work", "w2", 0, &json!({"id": "w2", "phase": "open"}), None)
            .expect("write w2 into wal");
        assert!(
            has_live_wal_sidecar(&db_path),
            "active WAL writer must be detected as live WAL sidecar"
        );
        let inspected = open_inspection(&store.root).expect("inspect live wal");
        assert!(
            head(&inspected, "work", "w2").expect("head w2").is_some(),
            "inspection must see live WAL writes"
        );

        let busy_err = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        );
        assert!(
            !is_readonly_open_error(&busy_err),
            "transient SQLITE_BUSY must never trigger immutable=1 fallback"
        );
        let ro_err = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
            None,
        );
        assert!(is_readonly_open_error(&ro_err));
    }

    #[test]
    fn synchronous_is_full_on_non_wal_modes_and_normal_only_on_wal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("sync_check.sqlite");
        let db = Connection::open(&db_path).expect("open");

        let is_wal = configure_synchronous_for_mode(&db, "delete").expect("delete mode");
        assert!(!is_wal);
        let sync_delete: i64 = db
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .expect("pragma sync");
        assert_eq!(sync_delete, 2, "rollback DELETE mode must enforce synchronous = FULL (2)");

        let is_wal = configure_synchronous_for_mode(&db, "truncate").expect("truncate mode");
        assert!(!is_wal);
        let sync_trunc: i64 = db
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .expect("pragma sync");
        assert_eq!(sync_trunc, 2, "rollback TRUNCATE mode must enforce synchronous = FULL (2)");

        let is_wal = configure_synchronous_for_mode(&db, "WAL").expect("wal mode");
        assert!(is_wal);
        let sync_wal: i64 = db
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .expect("pragma sync");
        assert_eq!(sync_wal, 1, "WAL mode may use synchronous = NORMAL (1)");
    }

    #[test]
    fn delivery_mandates_skips_null_or_partial_snapshot_references_without_crashing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::create(dir.path(), |tx| {
            write(tx, "work", "w1", 0, &json!({"id": "w1", "phase": "open"}), None)?;
            Ok(())
        })
        .expect("create store");
        let db = &store.db;

        // Accepted delivery whose snapshot is missing $.data.work.reference (SQL NULL).
        let partial_snap = put(
            db,
            &json!({"invocation": "inv-null", "data": {"work": {}}}),
        )
        .expect("partial snap");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,created,updated) VALUES('inv-null','w1','alice','accepted',?1,1,1)",
            params![partial_snap],
        )
        .expect("inv-null");
        write(
            db,
            "delivery",
            "d-null",
            0,
            &json!({"work": "w1", "owner": "alice", "title": "Legacy partial"}),
            Some("inv-null"),
        )
        .expect("d-null");

        // Valid accepted delivery alongside it.
        let valid_snap = put(
            db,
            &json!({"invocation": "inv-ok", "data": {"work": {"reference": "work:w1@1"}}}),
        )
        .expect("valid snap");
        db.execute(
            "INSERT INTO invocations(id,work,actor,state,snapshot,created,updated) VALUES('inv-ok','w1','alice','accepted',?1,1,1)",
            params![valid_snap],
        )
        .expect("inv-ok");
        write(
            db,
            "delivery",
            "d-ok",
            0,
            &json!({"work": "w1", "owner": "alice", "title": "Valid"}),
            Some("inv-ok"),
        )
        .expect("d-ok");

        let mandates = delivery_mandates(db, Some("w1")).expect("delivery_mandates must not fail on NULL");
        assert!(!mandates.contains_key("delivery:d-null@1"));
        assert_eq!(
            mandates
                .get("delivery:d-ok@1")
                .and_then(|v| v["delivered_under"].as_str()),
            Some("work:w1@1")
        );
    }

    #[test]
    fn delegated_tasks_migration_propagates_errors_and_handles_missing_columns() {
        let db = Connection::open_in_memory().expect("in-memory db");
        // Legacy DB without delegated_tasks table succeeds cleanly.
        ensure_delegated_tasks_model_columns(&db).expect("no table ok");
        ensure_delegated_tasks_execution_columns(&db).expect("no table ok");

        // Legacy delegated_tasks table missing the new columns.
        db.execute("CREATE TABLE delegated_tasks(task_id TEXT PRIMARY KEY)", [])
            .expect("create legacy table");
        // On a query_only connection, ALTER TABLE must fail instead of being swallowed.
        db.execute_batch("PRAGMA query_only = ON;").expect("query_only on");
        assert!(ensure_delegated_tasks_model_columns(&db).is_err());
        assert!(ensure_delegated_tasks_execution_columns(&db).is_err());

        // Re-enable writes: migrations succeed and are idempotent.
        db.execute_batch("PRAGMA query_only = OFF;").expect("query_only off");
        ensure_delegated_tasks_model_columns(&db).expect("migrate model cols");
        ensure_delegated_tasks_execution_columns(&db).expect("migrate exec cols");
        assert!(Store::delegated_tasks_has_model_columns(&db));
        assert!(delegated_tasks_has_execution_columns(&db));
        ensure_delegated_tasks_model_columns(&db).expect("idempotent model cols");
        ensure_delegated_tasks_execution_columns(&db).expect("idempotent exec cols");
    }
}
