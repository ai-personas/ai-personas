//! Publish an executor's scope only for the lifetime of its kernel lock. A new
//! executor publishes a fresh, already locked inode, so a read never delays
//! scheduling and a crashed process cannot leave an apparently live session.
use crate::neural::{failure, id, now, store, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufReader},
    path::{Path, PathBuf},
};

pub(super) const FILE_NAME: &str = ".runner-session.json";
const RUNNER_LOCK_FILE_NAME: &str = "runner.lock";
#[cfg(not(unix))]
const LOCK_FILE_NAME: &str = ".runner-session.lock";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunScope {
    Workspace,
    ActivityTree {
        work: String,
    },
    Selection {
        #[serde(skip_serializing_if = "Option::is_none")]
        work: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        persona: Option<String>,
    },
}

impl RunScope {
    pub(crate) fn selected(work: Option<&str>, persona: Option<&str>, from: Option<&str>) -> Self {
        if let Some(root) = from {
            Self::ActivityTree { work: root.into() }
        } else if work.is_none() && persona.is_none() {
            Self::Workspace
        } else {
            Self::Selection {
                work: work.map(str::to_owned),
                persona: persona.map(str::to_owned),
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunnerSession {
    pub id: String,
    pub scope: RunScope,
    pub watch: bool,
    pub started_at: i64,
    pub process_id: u32,
}

#[derive(Default, Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunnerObservation {
    #[default]
    Unobserved,
    Observed {
        session: RunnerSession,
        /// Current admitted work by persona, read from this executor's nonce.
        workers: BTreeMap<String, String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        finish_requested_by: Option<String>,
    },
    Unavailable {
        reason: String,
    },
}

impl RunnerObservation {
    pub fn has_worker(&self, work: &str, persona: &str) -> bool {
        matches!(self, Self::Observed { workers, .. } if workers.get(persona).is_some_and(|w| w == work))
    }
}

pub(crate) struct SessionOwner {
    pub id: String,
    path: PathBuf,
    _marker: File,
    workers_path: PathBuf,
    last_workers: BTreeMap<String, String>,
}

impl SessionOwner {
    pub fn publish(root: &Path, scope: RunScope, watch: bool) -> Result<Self> {
        let path = root.join(FILE_NAME);
        let session = RunnerSession {
            id: id("run")?,
            scope,
            watch,
            started_at: now(),
            process_id: std::process::id(),
        };
        #[cfg(unix)]
        let marker = {
            use std::os::fd::AsRawFd;
            let mut temp = tempfile::NamedTempFile::new_in(root)?;
            if unsafe { libc::flock(temp.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
            serde_json::to_writer(temp.as_file_mut(), &session)?;
            temp.persist(&path)?
        };
        #[cfg(not(unix))]
        let marker = {
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(root.join(LOCK_FILE_NAME))?;
            let mut locked = false;
            for attempt in 0..5 {
                match crate::platform::try_lock_exclusive(&lock) {
                    Ok(true) => {
                        locked = true;
                        break;
                    }
                    Ok(false) => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) => return Err(err.into()),
                }
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            if !locked {
                return Err(failure("another runner session owns this state"));
            }
            let mut temp = tempfile::NamedTempFile::new_in(root)?;
            serde_json::to_writer(temp.as_file_mut(), &session)?;
            temp.persist(&path)?;
            lock
        };
        Ok(Self {
            id: session.id,
            path,
            _marker: marker,
            workers_path: root.join(".runner-workers.json"),
            last_workers: BTreeMap::new(),
        })
    }

    pub async fn update_workers_async(&mut self, workers: &BTreeMap<String, String>) {
        if self.last_workers == *workers {
            return;
        }
        let workers_path = self.workers_path.clone();
        let id = self.id.clone();
        let next_workers = workers.clone();
        let res = tokio::task::spawn_blocking(move || {
            let ok = publish_workers_file(&workers_path, &id, &next_workers);
            (ok, next_workers)
        })
        .await;
        if let Ok((true, next_workers)) = res {
            self.last_workers = next_workers;
        }
    }
}

fn publish_workers_file(
    workers_path: &Path,
    session_id: &str,
    workers: &BTreeMap<String, String>,
) -> bool {
    let published = (|| -> Result<()> {
        let parent = workers_path
            .parent()
            .ok_or_else(|| failure("workers path has no parent directory"))?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut temp, &(session_id, workers))?;
        temp.persist(workers_path)?;
        Ok(())
    })();
    if published.is_err() {
        let _ = std::fs::remove_file(workers_path);
    }
    published.is_ok()
}

pub(crate) fn finish_requested(db: &Connection, session_id: Option<&str>) -> Result<bool> {
    let Some(id) = session_id else {
        return Ok(false);
    };
    let mut stmt = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM heads WHERE kind='run_finish' AND id=?1)",
    )?;
    Ok(stmt.query_row([id], |r| r.get(0))?)
}

impl Drop for SessionOwner {
    fn drop(&mut self) {
        // The primary runner.lock still belongs to this executor.
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.workers_path);
    }
}

pub(super) fn locked_by_owner(file: &File) -> io::Result<bool> {
    Ok(!crate::platform::try_lock_shared(file)?)
}

fn try_lock_runner_for_cleanup(root: &Path) -> Option<File> {
    let lock_path = root.join(RUNNER_LOCK_FILE_NAME);
    #[cfg(windows)]
    if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
        if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
            return None;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let runner_lock = opts.open(&lock_path).ok()?;
    #[cfg(unix)]
    let opened_meta = {
        use std::os::unix::fs::MetadataExt;
        let meta = runner_lock.metadata().ok()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return None;
        }
        meta
    };
    #[cfg(windows)]
    {
        let meta = runner_lock.metadata().ok()?;
        if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_file() {
            return None;
        }
    }
    if !matches!(crate::platform::try_lock_exclusive(&runner_lock), Ok(true)) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(path_meta) = std::fs::symlink_metadata(&lock_path) else {
            crate::platform::unlock_file(&runner_lock);
            return None;
        };
        if !path_meta.is_file()
            || path_meta.nlink() != 1
            || path_meta.dev() != opened_meta.dev()
            || path_meta.ino() != opened_meta.ino()
        {
            crate::platform::unlock_file(&runner_lock);
            return None;
        }
    }
    #[cfg(windows)]
    {
        let Ok(path_meta) = std::fs::symlink_metadata(&lock_path) else {
            crate::platform::unlock_file(&runner_lock);
            return None;
        };
        if crate::platform::is_reparse_or_symlink(&path_meta) || !path_meta.is_file() {
            crate::platform::unlock_file(&runner_lock);
            return None;
        }
    }
    Some(runner_lock)
}

fn cleanup_stale_session_files(root: &Path, path: &Path, lock_file: Option<&File>) {
    // Release the shared lock acquired by `locked_by_owner` before taking any
    // exclusive lock: Windows `LockFileEx` fails with `WouldBlock` when
    // upgrading a shared lock in place on the same file handle.
    if let Some(lock_file) = lock_file {
        crate::platform::unlock_file(lock_file);
    }
    // Acquire a non-blocking exclusive lock on `runner.lock` before unlinking
    // stale session/worker files so we never delete files belonging to a live
    // or starting runner.
    let Some(runner_lock) = try_lock_runner_for_cleanup(root) else {
        return;
    };
    match lock_file {
        Some(lock_file) => {
            if matches!(crate::platform::try_lock_exclusive(lock_file), Ok(true)) {
                #[cfg(unix)]
                let should_unlink = match (lock_file.metadata(), std::fs::metadata(path)) {
                    (Ok(fd_meta), Ok(path_meta)) => {
                        crate::platform::file_identity_key(&fd_meta)
                            == crate::platform::file_identity_key(&path_meta)
                    }
                    _ => false,
                };
                #[cfg(not(unix))]
                let should_unlink = true;
                if should_unlink {
                    let _ = std::fs::remove_file(path);
                    let _ = std::fs::remove_file(root.join(".runner-workers.json"));
                }
                crate::platform::unlock_file(lock_file);
            }
        }
        None => {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(root.join(".runner-workers.json"));
        }
    }
    crate::platform::unlock_file(&runner_lock);
}

fn current(root: &Path) -> Result<Option<RunnerSession>> {
    let path = root.join(FILE_NAME);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    #[cfg(unix)]
    {
        if !locked_by_owner(&file)? {
            cleanup_stale_session_files(root, &path, Some(&file));
            return Ok(None);
        }
        let session = serde_json::from_reader(BufReader::new(&file))?;
        if !locked_by_owner(&file)? {
            cleanup_stale_session_files(root, &path, Some(&file));
            return Ok(None);
        }
        Ok(Some(session))
    }
    #[cfg(not(unix))]
    {
        let lock_path = root.join(LOCK_FILE_NAME);
        let lock = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .or_else(|_| File::open(&lock_path))
        {
            Ok(lock) => lock,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                drop(file);
                cleanup_stale_session_files(root, &path, None);
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        if !locked_by_owner(&lock)? {
            drop(file);
            cleanup_stale_session_files(root, &path, Some(&lock));
            return Ok(None);
        }
        let session = serde_json::from_reader(BufReader::new(&file))?;
        if !locked_by_owner(&lock)? {
            drop(file);
            cleanup_stale_session_files(root, &path, Some(&lock));
            return Ok(None);
        }
        Ok(Some(session))
    }
}

pub fn observe_runner(root: &Path, db: &Connection) -> RunnerObservation {
    let read = || -> Result<_> {
        let Some(session) = current(root)? else {
            return Ok(RunnerObservation::Unobserved);
        };
        let finish_requested_by = store::head(db, "run_finish", &session.id)?
            .and_then(|r| r.body["requested_by"].as_str().map(str::to_owned));
        let workers = std::fs::File::open(root.join(".runner-workers.json"))
            .ok()
            .and_then(|file| {
                serde_json::from_reader::<_, (String, BTreeMap<String, String>)>(BufReader::new(file))
                    .ok()
            })
            .filter(|(id, _)| *id == session.id)
            .map(|(_, workers)| workers)
            .unwrap_or_default();
        Ok(RunnerObservation::Observed {
            session,
            workers,
            finish_requested_by,
        })
    };
    read().unwrap_or_else(|e| RunnerObservation::Unavailable {
        reason: e.to_string(),
    })
}

pub(crate) fn request_finish(
    root: &Path,
    db: &Connection,
    session_id: &str,
    operator: &str,
) -> Result<Value> {
    if let Some(existing) = store::head(db, "run_finish", session_id)? {
        return Ok(existing.body);
    }
    let session = current(root)?
        .filter(|runner| runner.id == session_id)
        .ok_or_else(|| {
            failure("This runner has finished or changed. Inspect the current runner.")
        })?;
    let request = json!({"session": session.id, "scope": session.scope, "requested_by": operator, "requested_at": now()});
    store::write(db, "run_finish", session_id, 0, &request, None)?;
    crate::neural::runner::notify_control_change(root);
    Ok(request)
}
