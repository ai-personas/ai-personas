use super::{asset_feedback, failure, handoff, runner::RunnerLock, store::Store, Result};
use crate::persona_model::{FeatureContract, ModelPackage};
use rusqlite::{backup::Backup, params, Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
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
    if integrity != "ok" || format != "neural-runtime-v3" {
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
    validate_archive_models(&db)?;
    super::provider_evidence::archive_check(&db)
}

fn validate_archive_models(db: &Connection) -> Result<()> {
    let contract = FeatureContract::standard();
    for persona in super::store::list(db, "persona")? {
        let owner = &persona.reference.id;
        if let Some(model_digest) = persona.body["model"].as_str().filter(|s| !s.is_empty()) {
            let package: ModelPackage = super::store::object(db, model_digest).map_err(|err| {
                failure(format!(
                    "Archive persona {owner} active model object {model_digest} is invalid or missing: {err}"
                ))
            })?;
            package.validate(&contract).map_err(|err| {
                failure(format!(
                    "Archive persona {owner} active model failed FeatureContract validation: {err}"
                ))
            })?;
            if package.persona != *owner {
                return Err(failure(format!(
                    "Archive persona {owner} active model belongs to {:?}, not {owner}",
                    package.persona
                )));
            }
            let wrapper_digest = package.digest().map_err(|err| {
                failure(format!(
                    "Archive persona {owner} active model digest check failed: {err}"
                ))
            })?;
            if wrapper_digest != model_digest {
                return Err(failure(format!(
                    "Archive persona {owner} active model wrapper digest mismatch (stored {model_digest}, computed {wrapper_digest})"
                )));
            }
            package.numerical_digest(&contract).map_err(|err| {
                failure(format!(
                    "Archive persona {owner} active model numerical digest check failed: {err}"
                ))
            })?;
        }
    }
    for cand in super::store::list(db, "candidate")? {
        let cand_handle = cand.reference.handle();
        let owner = cand.body["owner"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| failure(format!("Archive candidate {cand_handle} is missing owner")))?;
        let model_digest = cand.body["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                failure(format!(
                    "Archive candidate {cand_handle} is missing model digest"
                ))
            })?;
        let package: ModelPackage = super::store::object(db, model_digest).map_err(|err| {
            failure(format!(
                "Archive candidate {cand_handle} model object {model_digest} is invalid or missing: {err}"
            ))
        })?;
        package.validate(&contract).map_err(|err| {
            failure(format!(
                "Archive candidate {cand_handle} failed FeatureContract validation: {err}"
            ))
        })?;
        if package.persona != owner {
            return Err(failure(format!(
                "Archive candidate {cand_handle} model belongs to {:?}, not owner {owner}",
                package.persona
            )));
        }
        let wrapper_digest = package.digest().map_err(|err| {
            failure(format!(
                "Archive candidate {cand_handle} wrapper digest check failed: {err}"
            ))
        })?;
        if wrapper_digest != model_digest {
            return Err(failure(format!(
                "Archive candidate {cand_handle} wrapper digest mismatch (stored {model_digest}, computed {wrapper_digest})"
            )));
        }
        let computed_numerical = package.numerical_digest(&contract).map_err(|err| {
            failure(format!(
                "Archive candidate {cand_handle} numerical digest check failed: {err}"
            ))
        })?;
        if let Some(stored_numerical) = cand.body["numerical"].as_str() {
            if stored_numerical != computed_numerical {
                return Err(failure(format!(
                    "Archive candidate {cand_handle} numerical digest mismatch (stored {stored_numerical}, computed {computed_numerical})"
                )));
            }
        }
        if let (Some(pred_digest), Some(stored_prior_num)) = (
            package.predecessor.as_deref(),
            cand.body["prior_numerical"].as_str(),
        ) {
            let pred_pkg: ModelPackage =
                super::store::object(db, pred_digest).map_err(|err| {
                    failure(format!(
                        "Archive candidate {cand_handle} predecessor model {pred_digest} is invalid or missing: {err}"
                    ))
                })?;
            pred_pkg.validate(&contract).map_err(|err| {
                failure(format!(
                    "Archive candidate {cand_handle} predecessor model failed FeatureContract validation: {err}"
                ))
            })?;
            if pred_pkg.persona != owner {
                return Err(failure(format!(
                    "Archive candidate {cand_handle} predecessor model belongs to {:?}, not owner {owner}",
                    pred_pkg.persona
                )));
            }
            let pred_wrapper = pred_pkg.digest().map_err(|err| {
                failure(format!(
                    "Archive candidate {cand_handle} predecessor wrapper digest check failed: {err}"
                ))
            })?;
            if pred_wrapper != pred_digest {
                return Err(failure(format!(
                    "Archive candidate {cand_handle} predecessor wrapper digest mismatch"
                )));
            }
            let pred_numerical = pred_pkg.numerical_digest(&contract).map_err(|err| {
                failure(format!(
                    "Archive candidate {cand_handle} predecessor numerical digest check failed: {err}"
                ))
            })?;
            if pred_numerical != stored_prior_num {
                return Err(failure(format!(
                    "Archive candidate {cand_handle} prior_numerical digest mismatch"
                )));
            }
        }
    }
    Ok(())
}

fn decode_provider_output_for_scan<'a>(
    bytes: &'a [u8],
    max_bytes: usize,
) -> std::borrow::Cow<'a, [u8]> {
    const PROVIDER_OUTPUT_ZSTD_MAGIC: &[u8; 8] = b"\0AIPZST1";
    if bytes.starts_with(PROVIDER_OUTPUT_ZSTD_MAGIC) && bytes.len() >= 16 {
        let raw_len = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        if let Ok(cap) = usize::try_from(raw_len) {
            if cap <= max_bytes {
                if let Ok(raw) = zstd::bulk::decompress(&bytes[16..], cap) {
                    return std::borrow::Cow::Owned(raw);
                }
            }
        }
        if let Ok(decoder) = zstd::stream::Decoder::new(std::io::Cursor::new(&bytes[16..])) {
            let mut bounded = Vec::new();
            let mut limited = decoder.take(max_bytes as u64);
            if limited.read_to_end(&mut bounded).is_ok() && !bounded.is_empty() {
                return std::borrow::Cow::Owned(bounded);
            }
        }
    }
    std::borrow::Cow::Borrowed(bytes)
}

fn scan_archive_for_secrets(
    staged_path: &Path,
    live_secrets: &crate::secret_hygiene::LiveSecretSet,
) -> Result<crate::secret_hygiene::ScanReport> {
    const MAX_ARCHIVE_SCAN_OBJECT_BYTES: usize = 8 * 1024 * 1024;
    let db = Connection::open_with_flags(staged_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    let mut head_labels: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = db.prepare("SELECT kind, id, digest FROM heads")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let kind: String = row.get(0)?;
            let id: String = row.get(1)?;
            let digest: String = row.get(2)?;
            head_labels.entry(digest).or_insert_with(|| format!("{kind}:{id}"));
        }
    }
    let mut scan = crate::secret_hygiene::ScanReport::default();
    {
        let mut stmt =
            db.prepare("SELECT digest, bytes FROM objects WHERE length(bytes) <= ?1")?;
        let mut rows = stmt.query([MAX_ARCHIVE_SCAN_OBJECT_BYTES as i64])?;
        while let Some(row) = rows.next()? {
            let digest: String = row.get(0)?;
            let bytes = row.get_ref(1)?.as_blob()?;
            let label = head_labels
                .get(&digest)
                .cloned()
                .unwrap_or_else(|| format!("object:{}", &digest[..digest.len().min(12)]));
            scan.merge(crate::secret_hygiene::scan_bytes(
                &label,
                bytes,
                live_secrets,
            ));
        }
    }
    if let Ok(mut stmt) =
        db.prepare("SELECT receipt, bytes FROM provider_outputs WHERE length(bytes) <= ?1")
    {
        if let Ok(mut rows) = stmt.query([MAX_ARCHIVE_SCAN_OBJECT_BYTES as i64]) {
            while let Ok(Some(row)) = rows.next() {
                let Ok(receipt) = row.get::<_, String>(0) else {
                    continue;
                };
                let Ok(bytes) = row
                    .get_ref(1)
                    .and_then(|v| v.as_blob().map_err(rusqlite::Error::from))
                else {
                    continue;
                };
                let decoded =
                    decode_provider_output_for_scan(bytes, MAX_ARCHIVE_SCAN_OBJECT_BYTES);
                let label = format!("provider_output:{}", &receipt[..receipt.len().min(12)]);
                scan.merge(crate::secret_hygiene::scan_bytes(
                    &label,
                    decoded.as_ref(),
                    live_secrets,
                ));
            }
        }
    }
    Ok(scan)
}

pub fn backup_with_options(store: &Store, path: &Path, allow_secrets: bool) -> Result<Value> {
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
    let live_secrets = crate::secret_hygiene::collect_live_secrets_for_db(&store.db, &[]);
    let scan = scan_archive_for_secrets(&staged_path, &live_secrets)?;
    let included = vec![
        "workspace database snapshot (neural.sqlite: metadata, heads, versions, events, invocations, outbox, objects, asset_index, controls, provider_outputs, workspace_files, web_cache, object_provenance)".to_owned(),
    ];
    let excluded_local_only = vec![
        "provider key files (platform_key_file, openrouter_key_file)".to_owned(),
        "SIWC vaults and OAuth/sign-in tokens".to_owned(),
        "Codex credentials and auth_route codex_home".to_owned(),
        "Colab credentials, keyring, and local tunnel state".to_owned(),
        "host working directory".to_owned(),
        "host environment".to_owned(),
    ];
    let export_border = if scan.is_clean() {
        crate::secret_hygiene::ExportBorderReport::clean(
            "workspace_archive_backup",
            included,
            excluded_local_only,
        )
    } else if allow_secrets {
        crate::secret_hygiene::ExportBorderReport::overridden(
            "workspace_archive_backup",
            included,
            excluded_local_only,
            scan.findings.len(),
        )
    } else {
        return Err(failure(scan.format_block_error(
            "workspace archive backup",
            "Remove or remediate retained secrets, or pass --allow-secrets to override this export border block.",
        )));
    };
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
    Ok(json!({
        "archive": path.to_string_lossy(),
        "sha256": sha256,
        "format": "neural-runtime-v3",
        "execution_started": false,
        "export_border": &export_border,
        "included_in_archive": &export_border.included,
        "excluded_local_only": &export_border.excluded_local_only,
        "secret_findings_count": scan.findings.len(),
    }))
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
        if unsettled {
            return Err(failure("The archive has unsettled work. Restore its saved project folder or use a settled snapshot."));
        }
        cfg.working_directory = next.clone();
        super::store::write(db, "config", "runtime", current.reference.revision, &cfg, None)?
    };
    Ok(json!({"previous_directory":previous.to_string_lossy(),"working_directory":next.to_string_lossy(),"previous_config":current.reference.handle(),
        "config":config.handle(),"files_copied":false}))
}

fn rebuild_asset_index(db: &Connection) -> Result<usize> {
    db.execute("DELETE FROM asset_index", [])?;
    let mut rebuilt = 0usize;
    for asset in super::store::list(db, "asset")? {
        let path = asset.body["path"].as_str().ok_or_else(|| {
            failure(format!("Archive asset {} is missing path", asset.reference.id))
        })?;
        let owner = asset.body["owner"].as_str().ok_or_else(|| {
            failure(format!(
                "Archive asset {} is missing owner",
                asset.reference.id
            ))
        })?;
        let cues = serde_json::to_string(asset.body.get("cues").unwrap_or(&json!([])))?;
        db.execute(
            "INSERT INTO asset_index(id, path, owner, cues) VALUES(?1, ?2, ?3, ?4)",
            params![asset.reference.id, path, owner, cues],
        )?;
        rebuilt += 1;
    }
    Ok(rebuilt)
}

struct MovingDaySummary {
    rebuilt_asset_index_entries: usize,
    reconciled_dispatched_invocations: usize,
    reconciled_dispatched_outbox: usize,
    stopped_participations_preserved: usize,
    open_outcomes_preserved: usize,
    active_pegboard_warnings_preserved: usize,
    unresolved_lane_c_invocations: usize,
    unresolved_lane_c_outbox: usize,
}

fn reconcile_restored_state(db: &Connection) -> Result<MovingDaySummary> {
    let rebuilt_asset_index_entries = rebuild_asset_index(db)?;

    // Reconcile any hot-copied dispatched invocations into Lane C ('uncertain')
    // without waking or modifying any sleeping Stopped participation.
    let dispatched_invocations: Vec<(String, String, String, String)> = {
        let mut stmt = db.prepare(
            "SELECT id, work, actor, state FROM invocations
             WHERE state IN ('dispatched', 'probe_dispatched')
             ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let reconciled_dispatched_invocations = dispatched_invocations.len();
    for (call, work, actor, prior_state) in dispatched_invocations {
        db.execute(
            "UPDATE invocations SET state = 'uncertain', updated = ?2 WHERE id = ?1",
            params![call, super::now()],
        )?;
        super::store::event(
            db,
            &work,
            "runtime",
            &actor,
            "recovered_invocation",
            &json!({
                "invocation": call,
                "prior_state": prior_state,
                "remote_result_unknown": true,
                "automatic_retry": false,
                "restored_from_archive": true,
            }),
            Some(&call),
        )?;
    }

    // Reconcile any hot-copied dispatched outbox rows into Lane C ('uncertain')
    // without replaying host commands or waking sleeping participations.
    let dispatched_outbox: Vec<(String, String, String, String)> = {
        let mut stmt = db.prepare(
            "SELECT id, work, actor, invocation FROM outbox
             WHERE state = 'dispatched'
             ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let reconciled_dispatched_outbox = dispatched_outbox.len();
    for (effect, work, actor, call) in dispatched_outbox {
        db.execute(
            "UPDATE outbox SET state = 'uncertain' WHERE id = ?1 AND state = 'dispatched'",
            [&effect],
        )?;
        super::store::clear_outbox_claims_for(db, &effect)?;
        super::store::event(
            db,
            &work,
            "runtime",
            &actor,
            "uncertain_effect",
            &json!({
                "effect": effect,
                "automatic_retry": false,
                "restored_from_archive": true,
                "action": "Inspect the actual host state before deciding any new action",
            }),
            Some(&call),
        )?;
    }

    let stopped_participations_preserved = super::store::list(db, "participation")?
        .into_iter()
        .filter(|p| {
            p.body["continuation"]["kind"] == "stop" && p.body["pending_resume"].is_null()
        })
        .count();
    let open_outcomes_preserved = super::store::list(db, "outcome")?
        .into_iter()
        .filter(|o| handoff::unfinished(&o.body))
        .count();
    let mut active_pegboard_warnings_preserved = 0usize;
    for asset in super::store::list(db, "asset")? {
        active_pegboard_warnings_preserved +=
            asset_feedback::active_warnings(db, &asset.reference.id)?.len();
    }
    let unresolved_lane_c_invocations: i64 = db.query_row(
        "SELECT COUNT(*) FROM invocations WHERE state = 'uncertain'",
        [],
        |r| r.get(0),
    )?;
    let unresolved_lane_c_outbox: i64 = db.query_row(
        "SELECT COUNT(*) FROM outbox WHERE state = 'uncertain'",
        [],
        |r| r.get(0),
    )?;
    Ok(MovingDaySummary {
        rebuilt_asset_index_entries,
        reconciled_dispatched_invocations,
        reconciled_dispatched_outbox,
        stopped_participations_preserved,
        open_outcomes_preserved,
        active_pegboard_warnings_preserved,
        unresolved_lane_c_invocations: usize::try_from(unresolved_lane_c_invocations).unwrap_or(0),
        unresolved_lane_c_outbox: usize::try_from(unresolved_lane_c_outbox).unwrap_or(0),
    })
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
    let (selected_project, colab_binary_cleared, summary) = {
        let mut db = Connection::open(file.path())?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL")?;
        let tx = db.transaction()?;
        let colab_binary_cleared = sanitize_restored_colab_config(&tx)?;
        let selected = working_directory
            .map(|p| select_project(&tx, p, root, path))
            .transpose()?;
        let summary = reconcile_restored_state(&tx)?;
        let mut record = json!({
            "archive_sha256": sha256,
            "operator": operator,
            "restored_at": super::now(),
            "source_format": "neural-runtime-v3",
            "execution_started": false,
            "rebuilt_asset_index_entries": summary.rebuilt_asset_index_entries,
            "reconciled_dispatched_invocations": summary.reconciled_dispatched_invocations,
            "reconciled_dispatched_outbox": summary.reconciled_dispatched_outbox,
            "stopped_participations_preserved": summary.stopped_participations_preserved,
            "stopped_participations_resumed": false,
            "open_outcomes_preserved": summary.open_outcomes_preserved,
            "active_pegboard_warnings_preserved": summary.active_pegboard_warnings_preserved,
            "unresolved_lane_c_invocations": summary.unresolved_lane_c_invocations,
            "unresolved_lane_c_outbox": summary.unresolved_lane_c_outbox,
            "backfilled_comparisons": false,
            "fresh_live_proof_required": true,
        });
        if colab_binary_cleared {
            record["colab_binary_cleared"] = json!(true);
        }
        if let Some(project) = &selected {
            record["selected_project"] = project.clone();
        }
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
        (selected, colab_binary_cleared, summary)
    };
    file.as_file().sync_all()?;
    file.persist_noclobber(root.join("neural.sqlite"))
        .map_err(|e| e.error)?;
    super::store::invalidate_verified_schema(root);
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    let mut result = json!({
        "workspace": root.to_string_lossy(),
        "archive_sha256": sha256,
        "format": "neural-runtime-v3",
        "execution_started": false,
        "provider_files_and_shared_directory": "existing local configuration references",
        "source_activity_after_snapshot": "unknown",
        "rebuilt_asset_index_entries": summary.rebuilt_asset_index_entries,
        "reconciled_dispatched_invocations": summary.reconciled_dispatched_invocations,
        "reconciled_dispatched_outbox": summary.reconciled_dispatched_outbox,
        "stopped_participations_preserved": summary.stopped_participations_preserved,
        "stopped_participations_resumed": false,
        "open_outcomes_preserved": summary.open_outcomes_preserved,
        "active_pegboard_warnings_preserved": summary.active_pegboard_warnings_preserved,
        "unresolved_lane_c_invocations": summary.unresolved_lane_c_invocations,
        "unresolved_lane_c_outbox": summary.unresolved_lane_c_outbox,
        "backfilled_comparisons": false,
        "fresh_live_proof_required": true,
    });
    if colab_binary_cleared {
        result["colab_binary_cleared"] = json!(true);
    }
    if let Some(project) = selected_project {
        result["provider_files_and_shared_directory"] =
            json!("existing provider references; operator-selected project folder");
        result["selected_project"] = project;
    }
    Ok(result)
}

fn scrub_url_for_disclosure(raw: &str, live: &crate::secret_hygiene::LiveSecretSet) -> String {
    let trimmed = raw.trim();
    let stripped = crate::secret_hygiene::strip_url_userinfo(trimmed)
        .unwrap_or_else(|| trimmed.to_owned());
    crate::secret_hygiene::redact_text(&stripped, live).text
}

fn inspect_external_footprint_before_erasure(db_path: &Path) -> (Option<String>, Value) {
    let mut providers = BTreeSet::<String>::new();
    let mut models = BTreeSet::<String>::new();
    let mut web_destinations = BTreeSet::<String>::new();
    let mut persona_ids = BTreeSet::<String>::new();
    let mut working_directory: Option<String> = None;
    let mut inspection_error: Option<String> = None;

    if db_path.is_file() {
        match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(db) => {
                let _ = db.execute_batch("PRAGMA trusted_schema=OFF");
                let live_secrets = crate::secret_hygiene::collect_live_secrets_for_db(&db, &[]);
                if let Ok(Some(runtime)) = super::store::head(&db, "config", "runtime") {
                    working_directory = runtime.body["working_directory"]
                        .as_str()
                        .map(str::to_owned);
                    if let Some(local) = runtime.body.get("local_llm") {
                        if let Some(ep) = local.get("endpoint_base").and_then(Value::as_str) {
                            providers.insert(format!(
                                "local_llm:{}",
                                scrub_url_for_disclosure(ep, &live_secrets)
                            ));
                        }
                    }
                    if let Some(colab) = runtime.body.get("colab_cli") {
                        if let Some(ep) = colab.get("endpoint_base").and_then(Value::as_str) {
                            providers.insert(format!(
                                "colab_cli:{}",
                                scrub_url_for_disclosure(ep, &live_secrets)
                            ));
                        }
                    }
                    if runtime.body.get("auth_route").is_some_and(|v| !v.is_null()) {
                        providers.insert("codex_auth_route".to_owned());
                    }
                }
                if let Ok(personas) = super::store::list(&db, "persona") {
                    for persona in personas {
                        persona_ids.insert(persona.reference.id.clone());
                        if let Some(provider) = persona.body.get("provider") {
                            let mode = provider["mode"].as_str().unwrap_or("");
                            let endpoint = provider["endpoint_url"].as_str().unwrap_or("");
                            if !mode.is_empty() || !endpoint.is_empty() {
                                let cleaned = if endpoint.is_empty() {
                                    mode.to_owned()
                                } else {
                                    format!(
                                        "{mode}:{}",
                                        scrub_url_for_disclosure(endpoint, &live_secrets)
                                    )
                                };
                                providers.insert(cleaned);
                            }
                            if let Some(model) = provider["model"]
                                .as_str()
                                .filter(|m| !m.trim().is_empty())
                            {
                                models.insert(model.to_owned());
                            }
                        }
                    }
                }
                if let Ok(mut stmt) = db.prepare(
                    "SELECT DISTINCT o.bytes FROM invocations i JOIN objects o ON o.digest = i.receipt WHERE i.receipt IS NOT NULL",
                ) {
                    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)) {
                        for bytes in rows.flatten() {
                            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                                continue;
                            };
                            for key in [
                                "endpoint",
                                "endpoint_url",
                                "url",
                                "provider",
                                "transport_profile",
                            ] {
                                if let Some(s) = val.get(key).and_then(Value::as_str) {
                                    if !s.trim().is_empty() {
                                        providers
                                            .insert(scrub_url_for_disclosure(s, &live_secrets));
                                    }
                                }
                            }
                            if let Some(tp) = val
                                .get("audit")
                                .and_then(|a| a.get("transport_profile"))
                                .and_then(Value::as_str)
                            {
                                if !tp.trim().is_empty() {
                                    providers.insert(scrub_url_for_disclosure(tp, &live_secrets));
                                }
                            }
                            for key in ["model", "requested_model", "reported_model"] {
                                if let Some(model) = val.get(key).and_then(Value::as_str) {
                                    if !model.trim().is_empty() {
                                        models.insert(model.trim().to_owned());
                                    }
                                }
                            }
                        }
                    }
                }
                if let Ok(mut stmt) = db.prepare(
                    "SELECT DISTINCT o.bytes
                     FROM objects o
                     WHERE o.digest IN (
                         SELECT digest FROM versions WHERE kind = 'configuration_change'
                         UNION
                         SELECT digest FROM heads WHERE kind = 'configuration_change'
                     )",
                ) {
                    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)) {
                        for bytes in rows.flatten() {
                            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                                continue;
                            };
                            for side_key in ["previous", "selected"] {
                                let Some(side) = val.get(side_key).and_then(Value::as_object)
                                else {
                                    continue;
                                };
                                let mode = side
                                    .get("mode")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("");
                                let endpoint = side
                                    .get("endpoint_url")
                                    .or_else(|| side.get("endpoint"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("");
                                if !mode.is_empty() || !endpoint.is_empty() {
                                    let cleaned = if mode.is_empty() {
                                        scrub_url_for_disclosure(endpoint, &live_secrets)
                                    } else if endpoint.is_empty() {
                                        scrub_url_for_disclosure(mode, &live_secrets)
                                    } else {
                                        format!(
                                            "{}:{}",
                                            scrub_url_for_disclosure(mode, &live_secrets),
                                            scrub_url_for_disclosure(endpoint, &live_secrets)
                                        )
                                    };
                                    providers.insert(cleaned);
                                }
                                for key in ["transport_profile", "provider"] {
                                    if let Some(s) = side
                                        .get(key)
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        providers
                                            .insert(scrub_url_for_disclosure(s, &live_secrets));
                                    }
                                }
                                for model_key in ["model", "requested_model", "reported_model"] {
                                    if let Some(model) = side
                                        .get(model_key)
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|m| !m.is_empty())
                                    {
                                        models.insert(model.to_owned());
                                    }
                                }
                            }
                        }
                    }
                }
                if let Ok(mut stmt) = db.prepare("SELECT DISTINCT kind, cache_key FROM web_cache") {
                    if let Ok(rows) = stmt.query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    }) {
                        for row in rows.flatten() {
                            let (kind, key) = row;
                            if key.starts_with("http://") || key.starts_with("https://") {
                                web_destinations
                                    .insert(scrub_url_for_disclosure(&key, &live_secrets));
                            } else if !key.trim().is_empty() {
                                let redacted =
                                    crate::secret_hygiene::redact_text(&key, &live_secrets).text;
                                web_destinations.insert(format!("{kind}:{redacted}"));
                            }
                        }
                    }
                }
                if let Ok(mut stmt) = db.prepare(
                    "SELECT o.bytes FROM outbox ob JOIN objects o ON o.digest = ob.operation
                     WHERE json_valid(CAST(o.bytes AS TEXT))
                       AND json_extract(CAST(o.bytes AS TEXT), '$.tool') IN ('web.browse', 'web.fetch', 'web.search')",
                ) {
                    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)) {
                        for bytes in rows.flatten() {
                            let Ok(op) = serde_json::from_slice::<Value>(&bytes) else {
                                continue;
                            };
                            if let Some(url) = op["input"]["url"].as_str() {
                                if !url.trim().is_empty() {
                                    web_destinations
                                        .insert(scrub_url_for_disclosure(url, &live_secrets));
                                }
                            }
                            if let Some(query) = op["input"]["query"].as_str() {
                                if !query.trim().is_empty() {
                                    let redacted =
                                        crate::secret_hygiene::redact_text(query, &live_secrets)
                                            .text;
                                    web_destinations.insert(format!("search:{redacted}"));
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                inspection_error = Some(err.to_string());
            }
        }
    }

    let mut host_persona_vault_entries = Vec::<Value>::new();
    if let Some(vault_dir) = super::vault::default_vault_dir() {
        for persona_id in &persona_ids {
            if super::vault::validate_persona_id(persona_id).is_err() {
                continue;
            }
            let entry_file = vault_dir.join(format!("{persona_id}.json"));
            match super::vault::load_entry_from(&vault_dir, persona_id) {
                Ok(Some(entry)) => {
                    host_persona_vault_entries.push(json!({
                        "persona_id": entry.persona_id,
                        "epoch": entry.epoch,
                        "numerical_digest": entry.numerical_digest,
                        "updated_unix": entry.updated_unix,
                        "path": entry_file.display().to_string(),
                        "erased": false,
                    }));
                }
                Ok(None) => {}
                Err(_) => {
                    if std::fs::symlink_metadata(&entry_file).is_ok() {
                        host_persona_vault_entries.push(json!({
                            "persona_id": persona_id,
                            "path": entry_file.display().to_string(),
                            "erased": false,
                            "unreadable": true,
                        }));
                    }
                }
            }
        }
    }

    let mut report = json!({
        "providers": providers.into_iter().collect::<Vec<_>>(),
        "models": models.into_iter().collect::<Vec<_>>(),
        "web_destinations": web_destinations.into_iter().collect::<Vec<_>>(),
        "host_persona_vault_entries": host_persona_vault_entries,
        "host_persona_vault_erased": false,
        "working_directory_untouched": &working_directory,
        "note": "Remote provider logs, model inference copies, visited web destinations, host-global Studio persona vault entries, exported archives/deliveries, credential files outside the state root, and the host working directory are outside local state-root control and were NOT erased.",
    });
    if let Some(err) = inspection_error {
        report["pre_erasure_inspection_error"] = json!(err);
    }
    (working_directory, report)
}

/// Remove only local runtime state-root database, lock, session, stream, and
/// staging files after acquiring `RunnerLock` (guaranteeing no active runner).
/// Never modifies or deletes `working_directory` or any remote/exported copies.
pub fn erase_workspace(root: &Path, reason: &str) -> Result<Value> {
    if reason.trim().is_empty() {
        return Err(failure(
            "Give a non-empty reason for erasing the local workspace state",
        ));
    }
    if !root.is_dir() {
        return Err(failure(format!(
            "Workspace state root does not exist or is not a directory: {}",
            root.display()
        )));
    }
    let lock = RunnerLock::acquire(root)?;
    let db_path = root.join("neural.sqlite");
    let (working_directory, external_copies_outside_host_control) =
        inspect_external_footprint_before_erasure(&db_path);

    let mut deleted_local_files = Vec::new();
    let known_files = [
        "neural.sqlite",
        "neural.sqlite-wal",
        "neural.sqlite-shm",
        "neural.sqlite-journal",
        ".runner-session.json",
        ".runner-workers.json",
    ];
    for name in known_files {
        let candidate = root.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
            if meta.file_type().is_file() {
                std::fs::remove_file(&candidate)?;
                deleted_local_files.push(name.to_owned());
            }
        }
    }
    super::store::invalidate_verified_schema(root);
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let fname = entry.file_name();
        let name = fname.to_string_lossy();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if name
            .strip_prefix(".stream-")
            .is_some_and(|suffix| suffix.len() == 64 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
            && file_type.is_file()
        {
            std::fs::remove_file(entry.path())?;
            deleted_local_files.push(name.into_owned());
        } else if (name.starts_with(".personas-init-")
            || name.starts_with(".personas-restore-")
            || name.starts_with(".personas-archive-"))
            && file_type.is_dir()
        {
            std::fs::remove_dir_all(entry.path())?;
            deleted_local_files.push(name.into_owned());
        }
    }
    drop(lock);
    let lock_path = root.join("runner.lock");
    if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
        if meta.file_type().is_file() {
            std::fs::remove_file(&lock_path)?;
            deleted_local_files.push("runner.lock".to_owned());
        }
    }
    #[cfg(unix)]
    let _ = File::open(root).and_then(|d| d.sync_all());
    Ok(json!({
        "workspace": root.to_string_lossy(),
        "reason": reason,
        "erased_at": super::now(),
        "erasure_scope": "local_state_root_only",
        "remote_copies_erased": false,
        "working_directory_erased": false,
        "working_directory": working_directory,
        "deleted_local_files": deleted_local_files,
        "external_copies_outside_host_control": external_copies_outside_host_control,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::protocol::{Persona, PersonaOrigin};
    use crate::persona_model::{Parameter, Tensor};

    struct ArchiveVaultEnvGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl ArchiveVaultEnvGuard {
        fn set(path: &Path) -> Self {
            let prev = std::env::var_os("AI_PERSONAS_VAULT_DIR");
            std::env::set_var("AI_PERSONAS_VAULT_DIR", path);
            Self { prev }
        }
    }

    impl Drop for ArchiveVaultEnvGuard {
        fn drop(&mut self) {
            match self.prev.as_deref() {
                Some(v) => std::env::set_var("AI_PERSONAS_VAULT_DIR", v),
                None => std::env::remove_var("AI_PERSONAS_VAULT_DIR"),
            }
        }
    }

    #[test]
    fn erase_workspace_discloses_matching_host_vault_entries_without_deleting_them() {
        let _lock = crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().expect("tempdir");
        let vault_dir = dir.path().join("vault");
        let _env = ArchiveVaultEnvGuard::set(&vault_dir);

        let contract = FeatureContract::standard();
        let pkg = ModelPackage {
            version: 1,
            persona: "ada".to_owned(),
            contract: contract.digest().expect("contract digest"),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: 0.25,
            }],
            intent: "erase disclosure test".to_owned(),
            evidence: vec!["experience:event-1@1".to_owned()],
        };
        let secret_seed = "PRIVATE_SEED_NOT_IN_ERASURE_RECEIPT";
        let persona = Persona {
            id: "ada".to_owned(),
            label: "Ada".to_owned(),
            seed: secret_seed.to_owned(),
            seed_author: "operator".to_owned(),
            origin: PersonaOrigin::FreshSeed,
            model: Some(pkg.digest().expect("pkg digest")),
            epoch: 2,
            lifecycle: "active".to_owned(),
            provider: crate::provider::DirectSettings::acp("auto", "default"),
        };
        let vault_path = super::super::vault::save_adopted_persona(
            &super::super::vault::VaultAdoptionExport {
                persona: persona.clone(),
                package: pkg,
                prior_numerical_digest: None,
                transition: "activation".to_owned(),
                reason: Some("E2".to_owned()),
                workspace_root: PathBuf::from("/tmp/ws-erase"),
            },
        )
        .expect("save vault")
        .expect("vault path");

        let ws_root = dir.path().join("ws");
        let st = Store::create(&ws_root, |db| {
            super::super::store::write(db, "persona", "ada", 0, &persona, None)?;
            Ok(())
        })
        .expect("create workspace");
        drop(st);

        let receipt = erase_workspace(&ws_root, "cleanup test").expect("erase workspace");
        assert!(!receipt.to_string().contains(secret_seed));
        assert!(vault_path.is_file(), "vault entry must not be deleted by local workspace erasure");

        let external = &receipt["external_copies_outside_host_control"];
        assert_eq!(external["host_persona_vault_erased"], false);
        let disclosed = external["host_persona_vault_entries"]
            .as_array()
            .expect("vault entries array");
        assert_eq!(disclosed.len(), 1);
        assert_eq!(disclosed[0]["persona_id"], "ada");
        assert_eq!(disclosed[0]["epoch"], 2);
        assert_eq!(disclosed[0]["erased"], false);
    }
}
