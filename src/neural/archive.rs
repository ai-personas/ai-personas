use super::{failure, store::Store, Result};
use rusqlite::{backup::Backup, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{Read, Seek},
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn publish_noclobber(from: &Path, to: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        // Both names are live C strings. Even an empty directory created by
        // a competing export must retain its original contents and identity.
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                lpExistingFileName: *const u16,
                lpNewFileName: *const u16,
                dwFlags: u32,
            ) -> i32;
        }
        let encode = |p: &Path| -> Result<Vec<u16>> {
            let mut wide: Vec<u16> = p.as_os_str().encode_wide().collect();
            if wide.contains(&0) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path contains interior NUL",
                )
                .into());
            }
            wide.push(0);
            Ok(wide)
        };
        let from_w = encode(from)?;
        let to_w = encode(to)?;
        // MoveFileExW with flags = 0 atomically fails with ERROR_ALREADY_EXISTS
        // if `to` exists (no MOVEFILE_REPLACE_EXISTING), preventing TOCTOU races.
        if unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        if to.try_exists()? {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
        }
        std::fs::rename(from, to)?;
    }
    Ok(())
}

pub(super) fn publish_directory(from: &Path, to: &Path) -> Result<()> {
    publish_noclobber(from, to)
}

fn digest(file: &mut File) -> Result<String> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

fn inspect(path: &Path) -> Result<()> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    let format: String =
        db.query_row("SELECT value FROM metadata WHERE key='format'", [], |r| {
            r.get(0)
        })?;
    if integrity != "ok" || format != "neural-runtime-v2" {
        return Err(failure("Archive integrity or workspace format differs"));
    }
    let missing: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
        [],
        |r| r.get(0),
    )?;
    if missing {
        return Err(failure("Archive contains a missing database dependency"));
    }
    let snapshot_digests: HashSet<String> = {
        let mut stmt = db.prepare_cached(
            "SELECT DISTINCT snapshot FROM invocations WHERE snapshot IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<HashSet<_>, _>>()?
    };
    let mut present_digests = HashSet::new();
    let mut referenced_data_refs = HashSet::new();
    {
        let mut objects = db.prepare_cached("SELECT digest,bytes FROM objects")?;
        let mut rows = objects.query([])?;
        while let Some(row) = rows.next()? {
            let expected: String = row.get(0)?;
            let blob = row.get_ref(1)?.as_blob()?;
            if crate::store::sha256_bytes(blob) != expected {
                return Err(failure("A retained content digest differs in the archive"));
            }
            if snapshot_digests.contains(&expected)
                && blob.windows(12).any(|w| w == br#""data_refs":"#)
            {
                let value: Value = serde_json::from_slice(blob)
                    .map_err(|_| failure("Archive contains a malformed snapshot object"))?;
                if let Some(refs_val) = value.get("data_refs") {
                    let refs_map = refs_val.as_object().ok_or_else(|| {
                        failure("Archive contains a malformed snapshot data_refs map")
                    })?;
                    for target in refs_map.values() {
                        let ref_digest = target
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                failure("Archive contains a malformed snapshot data_refs digest")
                            })?;
                        referenced_data_refs.insert(ref_digest.to_owned());
                    }
                }
            }
            present_digests.insert(expected);
        }
    }
    if !referenced_data_refs.is_empty() {
        let mut stmt = db.prepare_cached("SELECT bytes FROM objects WHERE digest=?1")?;
        for ref_digest in &referenced_data_refs {
            if !present_digests.contains(ref_digest) {
                return Err(failure(
                    "Archive contains a missing snapshot data_refs dependency",
                ));
            }
            let valid_json: bool = stmt.query_row([ref_digest.as_str()], |row| {
                let blob = row.get_ref(0)?.as_blob()?;
                Ok(serde_json::from_slice::<serde::de::IgnoredAny>(blob).is_ok())
            })?;
            if !valid_json {
                return Err(failure(
                    "Archive contains a malformed snapshot data_refs target object",
                ));
            }
        }
    }
    if let Some(runtime) = super::store::head(&db, "config", "runtime")? {
        let cfg: super::runner::Config = serde_json::from_value(runtime.body)?;
        cfg.validate_route_exclusivity()?;
        if let Some(colab) = cfg.colab_cli.as_ref() {
            crate::colab_cli::normalize_colab_endpoint_base(&colab.endpoint_base)
                .map_err(|err| failure(format!("Archive Colab CLI endpoint is invalid: {err}")))?;
        }
    }
    super::provider_evidence::archive_check(&db)
}

pub(super) fn backup(store: &Store, path: &Path) -> Result<Value> {
    let stage = tempfile::Builder::new()
        .prefix(".personas-archive-")
        .tempdir_in(parent(path))?;
    let staged_path = stage.path().join("archive.sqlite");
    if let Some(dest_str) = staged_path.to_str() {
        // VACUUM INTO copies a single consistent WAL read snapshot without
        // restarting when concurrent writers commit, preventing online-backup livelock.
        store.db.execute("VACUUM INTO ?1", [dest_str])?;
        let destination = Connection::open(&staged_path)?;
        // A portable archive has no outstanding WAL or platform sidecar files.
        destination.execute_batch("PRAGMA journal_mode=DELETE")?;
        destination.close().map_err(|(_, e)| e)?;
    } else {
        // Non-UTF-8 path fallback: bounded single-shot snapshot backup.
        let mut destination = Connection::open(&staged_path)?;
        {
            let backup = Backup::new(&store.db, &mut destination)?;
            let mut completed = false;
            for _ in 0..32 {
                match backup.step(-1)? {
                    rusqlite::backup::StepResult::Done => {
                        completed = true;
                        break;
                    }
                    rusqlite::backup::StepResult::Busy
                    | rusqlite::backup::StepResult::Locked => {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    rusqlite::backup::StepResult::More | _ => {}
                }
            }
            if !completed {
                return Err(failure("Timed out waiting for a consistent archive snapshot"));
            }
        }
        destination.execute_batch("PRAGMA journal_mode=DELETE")?;
        destination.close().map_err(|(_, e)| e)?;
    }
    inspect(&staged_path)?;
    let sha256 = {
        let mut staged_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&staged_path)?;
        staged_file.sync_all()?;
        digest(&mut staged_file)?
    };
    publish_noclobber(&staged_path, path)?;
    #[cfg(unix)]
    File::open(parent(path))?.sync_all()?;
    Ok(
        json!({"archive":path.to_string_lossy(),"sha256":sha256,"format":"neural-runtime-v2","execution_started":false}),
    )
}

fn expand_tilde_path(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = crate::platform::home_dir() {
            return home;
        }
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = crate::platform::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn canonicalize_for_overlap(path: &Path) -> Option<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    if let Ok(canon) = crate::platform::canonicalize(&abs) {
        return Some(canon);
    }
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if let Ok(canon) = crate::platform::canonicalize(&normalized) {
        return Some(canon);
    }
    let mut suffix = Vec::new();
    let mut cursor = normalized.as_path();
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        if parent.exists() {
            if let Ok(mut canon) = crate::platform::canonicalize(parent) {
                for part in suffix.into_iter().rev() {
                    canon.push(part);
                }
                return Some(canon);
            }
            break;
        }
        cursor = parent;
    }
    Some(normalized)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn colab_binary_inside_dir(raw: &str, dir: &Path) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let expanded = expand_tilde_path(trimmed);
    let has_separator = trimmed.contains('/') || trimmed.contains('\\');
    if has_separator || expanded.is_absolute() {
        if canonicalize_for_overlap(&expanded).is_some_and(|p| p.starts_with(dir)) {
            return true;
        }
        if let Some(parent) = expanded.parent().filter(|p| !p.as_os_str().is_empty()) {
            if canonicalize_for_overlap(parent).is_some_and(|p| p.starts_with(dir)) {
                return true;
            }
        }
        return false;
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for entry in std::env::split_paths(&path_env) {
            for candidate in crate::platform::executable_candidates(&entry, trimmed) {
                if crate::platform::is_executable_file(&candidate) {
                    if canonicalize_for_overlap(&candidate).is_some_and(|p| p.starts_with(dir))
                        || canonicalize_for_overlap(&entry).is_some_and(|p| p.starts_with(dir))
                    {
                        return true;
                    }
                    return false;
                }
            }
        }
    }
    crate::colab_cli::find_colab_binary(Some(trimmed))
        .is_some_and(|resolved| canonicalize_for_overlap(&resolved).is_some_and(|p| p.starts_with(dir)))
}

/// Sanitize `WorkspaceColabConfig` when restoring an archive so an untrusted
/// `.sqlite` archive can never execute an arbitrary host binary via
/// `colab_binary` or redirect traffic off loopback via `endpoint_base`.
fn sanitize_restored_colab_config(db: &Connection) -> Result<bool> {
    let Some(current) = super::store::head(db, "config", "runtime")? else {
        return Ok(false);
    };
    let mut cfg: super::runner::Config = serde_json::from_value(current.body)?;
    cfg.validate_route_exclusivity()?;
    let Some(colab) = cfg.colab_cli.as_mut() else {
        return Ok(false);
    };
    let normalized_endpoint = crate::colab_cli::normalize_colab_endpoint_base(&colab.endpoint_base)
        .map_err(|err| failure(format!("Archive Colab CLI endpoint is invalid: {err}")))?;
    let cleared_binary = colab.colab_binary.take().is_some();
    let endpoint_changed = colab.endpoint_base != normalized_endpoint;
    colab.endpoint_base = normalized_endpoint;
    if cleared_binary || endpoint_changed {
        super::store::write(db, "config", "runtime", current.reference.revision, &cfg, None)?;
    }
    Ok(cleared_binary)
}

/// Select the backing directory for future work. All earlier decision inputs,
/// effect receipts and issued files keep their original paths and identities.
fn select_project(db: &Connection, directory: &Path, root: &Path, archive: &Path) -> Result<Value> {
    let next = crate::platform::canonicalize(directory).map_err(|error| {
        failure(format!("Cannot open the selected project folder {}: {error}", directory.display()))
    })?;
    let destination = crate::platform::canonicalize(root)?;
    if !next.is_dir() || next.starts_with(&destination) || destination.starts_with(&next)
        || crate::platform::canonicalize(archive)?.starts_with(&next)
    {
        return Err(failure("Choose an existing project folder separate from the archive and private workspace."));
    }
    let current = super::store::required(db, "config", "runtime")?;
    let mut cfg: super::runner::Config = serde_json::from_value(current.body)?;
    cfg.validate_route_exclusivity()?;
    if let Some(colab) = cfg.colab_cli.as_ref() {
        crate::colab_cli::normalize_colab_endpoint_base(&colab.endpoint_base)
            .map_err(|err| failure(format!("Archive Colab CLI endpoint is invalid: {err}")))?;
    }
    let colab_overlaps_next = cfg.colab_cli.as_ref().is_some_and(|colab| {
        let binary_inside = colab
            .colab_binary
            .as_deref()
            .is_some_and(|raw| colab_binary_inside_dir(raw, &next));
        let state_overlaps = crate::colab_cli::state_dir()
            .and_then(|dir| canonicalize_for_overlap(&dir))
            .is_some_and(|dir| paths_overlap(&dir, &next));
        let data_overlaps = crate::colab_cli::data_dir()
            .and_then(|dir| canonicalize_for_overlap(&dir))
            .is_some_and(|dir| paths_overlap(&dir, &next));
        binary_inside || state_overlaps || data_overlaps
    });
    if cfg.platform_key_file.as_ref().is_some_and(|p| p.starts_with(&next))
        || cfg.openrouter_key_file.as_ref().is_some_and(|p| p.starts_with(&next))
        || cfg.auth_route.as_ref().is_some_and(|r| r.codex_home.starts_with(&next) || next.starts_with(&r.codex_home))
        || colab_overlaps_next
    {
        return Err(failure("Keep the project folder separate from private provider files."));
    }
    let previous = cfg.working_directory.clone();
    let config = if previous == next {
        current.reference.clone()
    } else {
        let unsettled: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM invocations WHERE state IN
             ('prepared','dispatched','responded','probe_prepared','probe_dispatched','uncertain'))
             OR EXISTS(SELECT 1 FROM outbox WHERE state IN ('pending','dispatched','uncertain'))",
            [], |r| r.get(0),
        )?;
        if unsettled || !super::store::job_index(db, true)?.is_empty() {
            return Err(failure("The archive has unsettled work. Restore its saved project folder or use a settled snapshot."));
        }
        cfg.working_directory = next.clone();
        super::store::write(db, "config", "runtime", current.reference.revision, &cfg, None)?
    };
    Ok(json!({"previous_directory":previous.to_string_lossy(),"working_directory":next.to_string_lossy(),"previous_config":current.reference.handle(),
        "config":config.handle(),"files_copied":false}))
}

pub(super) fn restore(
    root: &Path,
    path: &Path,
    expected: Option<&str>,
    working_directory: Option<&Path>,
    operator: &str,
) -> Result<Value> {
    let expected = expected
        .map(|value| {
            let normalized = value.trim().to_ascii_lowercase();
            if normalized.len() != 64
                || !normalized
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(failure(
                    "Supply a 64-character hexadecimal SHA-256 fingerprint",
                ));
            }
            Ok(normalized)
        })
        .transpose()?;
    if root.join("neural.sqlite").try_exists()? {
        return Err(failure(format!(
            "A workspace already exists at {}; restore into a new folder",
            root.display()
        )));
    }
    let mut source = File::open(path)?;
    let mut dirs = std::fs::DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dirs.mode(0o700);
    }
    dirs.create(root)?;
    let stage = tempfile::Builder::new()
        .prefix(".personas-restore-")
        .tempdir_in(root)?;
    let mut file = tempfile::NamedTempFile::new_in(stage.path())?;
    std::io::copy(&mut source, file.as_file_mut())?;
    let sha256 = digest(file.as_file_mut())?;
    if expected.as_deref().is_some_and(|value| value != sha256) {
        return Err(failure(
            "Archive SHA-256 differs from the supplied fingerprint",
        ));
    }
    inspect(file.path())?;
    let (selected_project, colab_binary_cleared) = {
        let mut db = Connection::open(file.path())?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL")?;
        let tx = db.transaction()?;
        let colab_binary_cleared = sanitize_restored_colab_config(&tx)?;
        let selected = working_directory.map(|p| select_project(&tx, p, root, path)).transpose()?;
        let mut record = json!({"archive_sha256":sha256,"operator":operator,"restored_at":super::now(),
            "source_format":"neural-runtime-v2","execution_started":false});
        if colab_binary_cleared {
            record["colab_binary_cleared"] = json!(true);
        }
        if let Some(project) = &selected { record["selected_project"] = project.clone(); }
        super::store::write(&tx, "restoration", &super::id("restore")?, 0, &record, None)?;
        tx.commit()?;
        // Flush every WAL frame into the single main file and clear -wal/-shm
        // sidecars before persisting only the main database file.
        let busy: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        if busy != 0 {
            return Err(failure(
                "Could not flush staged restore database before publish",
            ));
        }
        db.execute_batch("PRAGMA journal_mode=DELETE;")?;
        db.close().map_err(|(_, error)| error)?;
        (selected, colab_binary_cleared)
    };
    file.as_file().sync_all()?;
    file.persist_noclobber(root.join("neural.sqlite"))
        .map_err(|e| e.error)?;
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    let mut result = json!({"workspace":root.to_string_lossy(),"archive_sha256":sha256,"format":"neural-runtime-v2","execution_started":false,
        "provider_files_and_shared_directory":"existing local configuration references","source_activity_after_snapshot":"unknown"});
    if colab_binary_cleared {
        result["colab_binary_cleared"] = json!(true);
    }
    if let Some(project) = selected_project {
        result["provider_files_and_shared_directory"] = json!("existing provider references; operator-selected project folder");
        result["selected_project"] = project;
    }
    Ok(result)
}
