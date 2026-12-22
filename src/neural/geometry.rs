//! Install and run the published OpenSCAD compiler against exact project files.
pub mod history;
mod member;
pub mod profile;
use super::{context, failure, operations, store, workspace::controlled, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::Cursor,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::Duration,
};

const PACKAGE: &str = "openscad-wasm-0.0.4";
const URL: &str = "https://cdn.jsdelivr.net/npm/openscad-wasm@0.0.4/openscad.js";
const MODULE_SHA256: &str = "129a861c3acc1070ea88d8806fa3c1f286fc5a6cb96d9252fd6e4f27a88079ab";
const MODULE_OBJECT: &str =
    "object:129a861c3acc1070ea88d8806fa3c1f286fc5a6cb96d9252fd6e4f27a88079ab";
const WORKER: &str = include_str!("openscad_worker.mjs");
const MAX_WORKER_STDOUT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WORKER_STDERR_BYTES: u64 = 4 * 1024 * 1024;
const RENDER_TIMEOUT: Duration = Duration::from_secs(120);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Install {
    /// Optional exact asset or object containing the published openscad.js from openscad-wasm 0.0.4. Omit to retrieve the pinned public release.
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Render {
    /// Exact OpenSCAD source asset revision, with its logical project path.
    pub reference: String,
    /// Exact companion assets for include, use, import or surface. Their library paths form the project tree.
    #[serde(default)]
    pub companions: Vec<String>,
    /// Overrides for named OpenSCAD variables. Values may be strings, finite numbers, booleans or vectors of these literals.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, serde_json_raw::Value>")]
    pub parameters: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Inspect {
    /// Optional delivery or request revision. Checks membership and the original file write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    /// Exact asset revision or byte object. For a ZIP, select the STL member.
    pub reference: String,
    /// Original case-sensitive path inside the referenced ZIP; omit for a standalone STL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
}

fn worker_sha256() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST
        .get_or_init(|| crate::store::sha256_bytes(WORKER.as_bytes()))
        .as_str()
}

#[cfg(unix)]
fn unix_euid() -> Option<u32> {
    Some(crate::platform::effective_uid())
}

fn sanitize_cache_token(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "user".to_owned()
    } else {
        cleaned
    }
}

fn runtime_cache_uid_or_user() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN
        .get_or_init(|| {
            #[cfg(unix)]
            if let Some(uid) = unix_euid() {
                return uid.to_string();
            }
            #[cfg(unix)]
            let env_user = std::env::var("USER").or_else(|_| std::env::var("LOGNAME"));
            #[cfg(not(unix))]
            let env_user = std::env::var("USERNAME").or_else(|_| std::env::var("USER"));
            env_user
                .map(|s| sanitize_cache_token(&s))
                .unwrap_or_else(|_| "user".to_owned())
        })
        .as_str()
}

fn create_private_dir_new(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn ensure_private_cache_dir(dir: &Path) -> std::io::Result<()> {
    match create_private_dir_new(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OpenSCAD runtime cache path is not a directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if let Some(uid) = unix_euid() {
            if meta.uid() != uid {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "OpenSCAD runtime cache directory owner mismatch",
                ));
            }
        }
        if (meta.permissions().mode() & 0o777) != 0o700 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            let refreshed = std::fs::symlink_metadata(dir)?;
            if refreshed.file_type().is_symlink()
                || !refreshed.is_dir()
                || (refreshed.permissions().mode() & 0o777) != 0o700
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "OpenSCAD runtime cache directory permissions could not be secured",
                ));
            }
            if let Some(uid) = unix_euid() {
                if refreshed.uid() != uid {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "OpenSCAD runtime cache directory owner changed",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn verify_worker_file(path: &Path) -> std::io::Result<()> {
    use std::io::Read;
    let sym_meta = std::fs::symlink_metadata(path)?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OpenSCAD worker path is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if let Some(uid) = unix_euid() {
            if sym_meta.uid() != uid {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "OpenSCAD worker file owner mismatch",
                ));
            }
        }
        if (sym_meta.permissions().mode() & 0o077) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "OpenSCAD worker file is accessible by group or others",
            ));
        }
    }
    if sym_meta.len() != WORKER.len() as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OpenSCAD worker file length mismatch",
        ));
    }
    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = open_opts.open(path)?;
    let fd_meta = file.metadata()?;
    if !fd_meta.is_file() || fd_meta.len() != WORKER.len() as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OpenSCAD worker descriptor mismatch",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sym_meta.dev() != fd_meta.dev() || sym_meta.ino() != fd_meta.ino() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "OpenSCAD worker inode changed during verification",
            ));
        }
    }
    let mut bytes = Vec::with_capacity(WORKER.len() + 1);
    file.take(WORKER.len() as u64 + 1).read_to_end(&mut bytes)?;
    if bytes != WORKER.as_bytes() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "OpenSCAD worker bytes differ from embedded source",
        ));
    }
    Ok(())
}

fn resolve_verified_script_path(verified_path: &Path) -> std::io::Result<PathBuf> {
    let resolved = match std::fs::canonicalize(verified_path) {
        Ok(canonical) => {
            #[cfg(windows)]
            let canonical = match canonical.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
                Some(stripped)
                    if !stripped.starts_with(r"UNC\")
                        && stripped.as_bytes().get(1) == Some(&b':') =>
                {
                    PathBuf::from(stripped)
                }
                _ => canonical,
            };
            canonical
        }
        Err(_) => verified_path.to_path_buf(),
    };
    if resolved != verified_path {
        verify_worker_file(&resolved)?;
    }
    Ok(resolved)
}

fn materialize_cached_worker() -> std::io::Result<PathBuf> {
    use std::io::Write;
    let base = std::env::temp_dir();
    if !base.exists() {
        std::fs::create_dir_all(&base)?;
    }
    let cache_dir = base.join(format!(
        "ai-personas-runtime-cache-{}",
        runtime_cache_uid_or_user()
    ));
    ensure_private_cache_dir(&cache_dir)?;
    let digest = worker_sha256();
    let target = cache_dir.join(format!("{digest}.mjs"));
    if verify_worker_file(&target).is_ok() {
        return resolve_verified_script_path(&target);
    }
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "OpenSCAD worker cache path is a directory",
            ));
        }
    }
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging = cache_dir.join(format!(".{digest}.{}.{seq}.tmp", std::process::id()));
    let mut file = create_private_file(&staging)?;
    if let Err(err) = file
        .write_all(WORKER.as_bytes())
        .and_then(|()| file.flush())
    {
        drop(file);
        let _ = std::fs::remove_file(&staging);
        return Err(err);
    }
    drop(file);
    if let Err(err) = std::fs::rename(&staging, &target) {
        if verify_worker_file(&target).is_ok() {
            let _ = std::fs::remove_file(&staging);
            return resolve_verified_script_path(&target);
        }
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                let _ = std::fs::remove_file(&target);
                if std::fs::rename(&staging, &target).is_ok() {
                    verify_worker_file(&target)?;
                    return resolve_verified_script_path(&target);
                }
            }
        }
        let _ = std::fs::remove_file(&staging);
        return Err(err);
    }
    verify_worker_file(&target)?;
    resolve_verified_script_path(&target)
}

struct TempWorker {
    dir: PathBuf,
    file: PathBuf,
}

impl Drop for TempWorker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

struct PreparedWorker {
    launch_path: PathBuf,
    _temp_guard: Option<TempWorker>,
}

fn materialize_temp_worker() -> std::io::Result<PreparedWorker> {
    use std::io::Write;
    let base = std::env::temp_dir();
    if !base.exists() {
        std::fs::create_dir_all(&base)?;
    }
    let pid = std::process::id();
    let digest = worker_sha256();
    let mut last_err = None;
    for _ in 0..32 {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!(".ai-personas-openscad-{pid}-{seq}"));
        match create_private_dir_new(&dir) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Err(err) =
                        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                    {
                        let _ = std::fs::remove_dir(&dir);
                        return Err(err);
                    }
                }
                let file_path = dir.join(format!("{digest}.mjs"));
                let write_res = create_private_file(&file_path).and_then(|mut f| {
                    f.write_all(WORKER.as_bytes())?;
                    f.flush()
                });
                if let Err(err) = write_res {
                    let _ = std::fs::remove_file(&file_path);
                    let _ = std::fs::remove_dir(&dir);
                    return Err(err);
                }
                let guard = TempWorker {
                    dir,
                    file: file_path,
                };
                verify_worker_file(&guard.file)?;
                let launch_path = resolve_verified_script_path(&guard.file)?;
                return Ok(PreparedWorker {
                    launch_path,
                    _temp_guard: Some(guard),
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "Unable to allocate temporary OpenSCAD worker directory",
        )
    }))
}

fn prepare_worker_script() -> std::io::Result<PreparedWorker> {
    match materialize_cached_worker() {
        Ok(launch_path) => Ok(PreparedWorker {
            launch_path,
            _temp_guard: None,
        }),
        Err(_) => materialize_temp_worker(),
    }
}

fn encoded_base64_len(len: usize) -> Result<usize> {
    len.checked_add(2)
        .and_then(|n| (n / 3).checked_mul(4))
        .ok_or_else(|| failure("Base64 payload length overflow"))
}

fn push_base64_json_str(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    let b64_len = encoded_base64_len(bytes.len())?;
    out.reserve(b64_len + 2);
    out.push(b'"');
    let start = out.len();
    out.resize(start + b64_len, 0);
    let written = STANDARD
        .encode_slice(bytes, &mut out[start..])
        .map_err(|e| failure(format!("Base64 encode failed: {e}")))?;
    out.truncate(start + written);
    out.push(b'"');
    Ok(())
}

fn version_payload(compiler: &[u8]) -> Result<Vec<u8>> {
    let b64_len = encoded_base64_len(compiler.len())?;
    let mut payload = Vec::with_capacity(b64_len + 32);
    payload.extend_from_slice(b"{\"version\":true,\"compiler\":");
    push_base64_json_str(&mut payload, compiler)?;
    payload.push(b'}');
    Ok(payload)
}

fn paths(db: &Connection, input: &Render) -> Result<BTreeMap<PathBuf, String>> {
    fn literal(value: &Value) -> bool {
        match value {
            Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
            Value::Array(values) => values.iter().all(literal),
            _ => false,
        }
    }
    for (name, value) in &input.parameters {
        let mut chars = name.chars();
        if !chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            || !literal(value)
        {
            return Err(failure(
                "Use OpenSCAD variable names and literal parameter values",
            ));
        }
    }
    let mut references = Vec::with_capacity(1 + input.companions.len());
    references.push(input.reference.clone());
    references.extend_from_slice(&input.companions);
    let paths = operations::package_paths(db, &references)?;
    if paths
        .keys()
        .any(|p| p.as_os_str().as_encoded_bytes().contains(&0))
    {
        return Err(failure("Project paths cannot contain a null byte"));
    }
    Ok(paths)
}

pub(super) fn validate_render(db: &Connection, input: &Render) -> Result<()> {
    paths(db, input).map(|_| ())
}

pub(super) fn validate_install(db: &Connection, input: &Install) -> Result<()> {
    validate_install_for(db, None, input)
}

pub(super) fn validate_install_for(
    db: &Connection,
    actor: Option<&str>,
    input: &Install,
) -> Result<()> {
    if let Some(source) = &input.source {
        let res = context::byte_resource_for(db, actor, source)?;
        if res.digest != MODULE_SHA256 {
            return Err(failure(
                "Compiler bytes differ from the pinned openscad-wasm 0.0.4 release",
            ));
        }
    }
    Ok(())
}

struct ProcessGroupKillGuard {
    #[cfg(any(unix, windows))]
    pgid: Option<u32>,
    active: bool,
}

impl ProcessGroupKillGuard {
    fn new(pgid: Option<u32>) -> Self {
        #[cfg(not(any(unix, windows)))]
        let _ = pgid;
        Self {
            #[cfg(any(unix, windows))]
            pgid,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for ProcessGroupKillGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(unix)]
        if let Some(pid) = self
            .pgid
            .and_then(|id| i32::try_from(id).ok())
            .filter(|&p| p > 1)
        {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        if let Some(pid) = self.pgid {
            let mut tk = std::process::Command::new("taskkill");
            tk.args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::platform::configure_no_window(&mut tk);
            let _ = tk.status();
        }
    }
}

async fn worker(payload: Vec<u8>, stopped: &mut impl FnMut() -> bool) -> Result<Value> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let node = super::workspace::node_executable()?;
    controlled(
        async move {
            let script = prepare_worker_script()?;
            let mut allow_read = OsString::from("--allow-fs-read=");
            allow_read.push(script.launch_path.as_os_str());
            let mut command = tokio::process::Command::new(&node);
            crate::platform::configure_tokio_no_window(&mut command);
            crate::platform::configure_process_group(command.as_std_mut());
            command.env_clear();
            #[cfg(windows)]
            for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            let mut child = command
                .arg("--permission")
                .arg(&allow_read)
                .arg(&script.launch_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let child_pgid = child.id();
            let mut pg_guard = ProcessGroupKillGuard::new(child_pgid);
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| failure("OpenSCAD worker input unavailable"))?;
            let stdout_pipe = child
                .stdout
                .take()
                .ok_or_else(|| failure("OpenSCAD worker stdout unavailable"))?;
            let mut stderr_pipe = child
                .stderr
                .take()
                .ok_or_else(|| failure("OpenSCAD worker stderr unavailable"))?;
            let send = async move {
                let res = stdin.write_all(&payload).await;
                drop(stdin);
                drop(payload);
                res
            };
            let read_stdout = async move {
                let mut buf = Vec::new();
                let mut limited = stdout_pipe.take(MAX_WORKER_STDOUT_BYTES + 1);
                limited.read_to_end(&mut buf).await?;
                drop(limited);
                Ok::<_, std::io::Error>(buf)
            };
            let read_stderr = async move {
                let mut buf = Vec::new();
                let mut truncated = false;
                let mut chunk = [0u8; 8192];
                loop {
                    let n = stderr_pipe.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    let rem = (MAX_WORKER_STDERR_BYTES as usize).saturating_sub(buf.len());
                    if rem > 0 {
                        let take = rem.min(n);
                        buf.extend_from_slice(&chunk[..take]);
                        if take < n {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                Ok::<_, std::io::Error>((buf, truncated))
            };
            let timed_outcome = {
                let io_and_wait = async {
                    tokio::join!(send, read_stdout, read_stderr, child.wait())
                };
                tokio::time::timeout(RENDER_TIMEOUT, io_and_wait).await
            };
            let (sent, stdout_res, stderr_res, status_res) = match timed_outcome {
                Ok(tuple) => {
                    pg_guard.disarm();
                    tuple
                }
                Err(_) => {
                    #[cfg(unix)]
                    if let Some(pid) = child_pgid
                        .and_then(|id| i32::try_from(id).ok())
                        .filter(|&p| p > 1)
                    {
                        unsafe {
                            libc::kill(-pid, libc::SIGKILL);
                        }
                    }
                    #[cfg(windows)]
                    if let Some(pid) = child_pgid {
                        let mut tk = tokio::process::Command::new("taskkill");
                        tk.args(["/PID", &pid.to_string(), "/T", "/F"])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        crate::platform::configure_tokio_no_window(&mut tk);
                        let _ = tk.status().await;
                    }
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    pg_guard.disarm();
                    drop(script);
                    return Err(failure(format!(
                        "OpenSCAD render timed out after {}s",
                        RENDER_TIMEOUT.as_secs()
                    )));
                }
            };
            drop(script);
            let status = status_res?;
            let stdout = stdout_res?;
            let (stderr, stderr_truncated) = stderr_res?;
            if !status.success() {
                let mut err_text = String::from_utf8_lossy(&stderr).into_owned();
                if stderr_truncated {
                    err_text.push_str(" ... [stderr truncated]");
                }
                return Err(failure(format!(
                    "OpenSCAD worker exited with {status}: {err_text}"
                )));
            }
            if (stdout.len() as u64) > MAX_WORKER_STDOUT_BYTES {
                return Err(failure(format!(
                    "OpenSCAD worker stdout exceeded {} MiB cap",
                    MAX_WORKER_STDOUT_BYTES / (1024 * 1024)
                )));
            }
            sent?;
            let mut report: Value = serde_json::from_slice(&stdout)?;
            report["host_executable"] = json!(node);
            if stderr_truncated {
                report["stderr_truncated"] = json!(true);
            }
            Ok(report)
        },
        stopped,
    )
    .await
}

fn existing(db: &Connection) -> Result<Option<Value>> {
    let Some(record) = store::head(db, "installation", PACKAGE)? else {
        return Ok(None);
    };
    if record.body["module"].as_str() != Some(MODULE_OBJECT) {
        return Err(failure(
            "Installed compiler identity differs from its package",
        ));
    }
    Ok(Some(
        json!({"installation":record.reference.handle(),"record":record.body}),
    ))
}

pub async fn install(
    root: &Path,
    actor: &str,
    invocation: Option<&str>,
    input: &Install,
    mut stopped: impl FnMut() -> bool,
) -> Result<Value> {
    let mut store = store::Store::open(root)?;
    let actor_scope = invocation.map(|_| actor);
    validate_install_for(&store.db, actor_scope, input)?;
    if let Some(mut installed) = existing(&store.db)? {
        store::bytes(&store.db, MODULE_SHA256)?;
        installed["already_installed"] = json!(true);
        return Ok(installed);
    }
    let (module, source) = if let Some(reference) = &input.source {
        let res = context::byte_resource_for(&store.db, actor_scope, reference)?;
        (res.bytes, reference.as_str())
    } else {
        let bytes = controlled(
            async {
                Ok(Vec::from(
                    crate::http_fetch::client_builder_with_env_tls(reqwest::Client::builder())
                        .https_only(true)
                        .build()?
                        .get(URL)
                        .send()
                        .await?
                        .error_for_status()?
                        .bytes()
                        .await?,
                ))
            },
            &mut stopped,
        )
        .await?;
        (bytes, URL)
    };
    if crate::store::sha256_bytes(&module) != MODULE_SHA256 {
        return Err(failure(
            "Downloaded compiler differs from its published package digest",
        ));
    }
    let probe = worker(version_payload(&module)?, &mut stopped).await?;
    let version = probe["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|m| m.starts_with("OpenSCAD version "));
    if probe["exit_code"] != 0 || version.is_none() {
        return Err(failure(format!("OpenSCAD version probe failed: {probe}")));
    }
    store.transaction(|db| {
        if let Some(mut installed)=existing(db)? {installed["already_installed"]=json!(true);return Ok(installed);}
        let digest=store::put_bytes(db,"text/javascript",&module)?;
        let body=json!({"package":"openscad-wasm","release":"0.0.4","module":format!("object:{digest}"),"module_bytes":module.len(),
            "source":source,"published_module":URL,"license":"GPL-2.0","installed_by":actor,"installed_at":super::now(),"origin":if invocation.is_some() {"persona"} else {"operator"},"invocation":invocation,
            "compiler_version":version,"host_at_install":probe["node"],"host_executable":probe["host_executable"],"probe":probe});
        let r=store::write(db,"installation",PACKAGE,0,&body,invocation)?;
        Ok(json!({"installation":r.handle(),"already_installed":false,"record":body}))
    })
}

fn read_mesh(bytes: &[u8]) -> Result<(stl_io::IndexedMesh, [f64; 3], [f64; 3])> {
    let mesh = stl_io::read_stl(&mut Cursor::new(bytes))?;
    if mesh.faces.is_empty() {
        return Err(failure("STL contains no triangles"));
    }
    let mut min = [f64::INFINITY; 3];
    let mut max = [f64::NEG_INFINITY; 3];
    for point in &mesh.vertices {
        for axis in 0..3 {
            let v = f64::from(point[axis]);
            if !v.is_finite() {
                return Err(failure("STL contains a nonfinite vertex"));
            }
            min[axis] = min[axis].min(v);
            max[axis] = max[axis].max(v);
        }
    }
    Ok((mesh, min, max))
}

pub fn measure(bytes: &[u8]) -> Result<Value> {
    let (mesh, min, max) = read_mesh(bytes)?;
    let span: [f64; 3] = std::array::from_fn(|axis| max[axis] - min[axis]);
    let edge_check = mesh.validate();
    Ok(
        json!({"triangles":mesh.faces.len(),"distinct_vertices":mesh.vertices.len(),"minimum":min,"maximum":max,"span":span,
        "units":"STL coordinates have no encoded unit","stl_io_0_8_5_validation":{"passed":edge_check.is_ok(),"diagnostic":edge_check.err().map(|e|e.to_string())}}),
    )
}

pub async fn inspect(root: &Path, input: Inspect) -> Result<Value> {
    inspect_for(root, None, input).await
}

pub async fn inspect_for(root: &Path, actor: Option<&str>, input: Inspect) -> Result<Value> {
    let root = root.to_owned();
    let actor = actor.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let mut store = store::Store::open(&root)?;
        let source = store.snapshot(|db| {
            member::MeshInput::read_for(
                db,
                actor.as_deref(),
                &input.reference,
                input.member.as_deref(),
                input.edition.as_deref(),
            )
        })?;
        let geometry = measure(&source.bytes)?;
        let object = format!("object:{}", source.digest);
        let lookup = if source.member.is_some() {
            &object
        } else {
            &input.reference
        };
        let mut result = json!({"reference":input.reference,"mesh":object,"bytes":source.bytes.len(),"geometry":geometry});
        if let Some(edition) = input.edition {
            result["package_edition"] = json!(edition);
        }
        let finish = |db: &rusqlite::Transaction<'_>| -> Result<_> {
            source.retain(db, &mut result)?;
            result["render_history"] =
                history::lookup_for(db, actor.as_deref(), &history::Lookup::first(lookup))?;
            Ok(result)
        };
        if source.member.is_some() {
            store.transaction(finish)
        } else {
            store.snapshot(finish)
        }
    })
    .await?
}

pub async fn render(
    root: &Path,
    input: &Render,
    stopped: impl FnMut() -> bool,
) -> Result<Value> {
    render_for(root, None, input, stopped).await
}

pub async fn render_for(
    root: &Path,
    actor: Option<&str>,
    input: &Render,
    mut stopped: impl FnMut() -> bool,
) -> Result<Value> {
    let mut store = store::Store::open(root)?;
    let installed = existing(&store.db)?.ok_or_else(|| {
        failure("Install the workspace compiler with geometry.install before rendering")
    })?;
    let module = store::bytes_arc(&store.db, MODULE_SHA256)?;
    let project_paths = paths(&store.db, input)?;
    let compiler_b64_len = encoded_base64_len(module.len())?;
    let mut payload = Vec::with_capacity(compiler_b64_len + 512);
    payload.extend_from_slice(b"{\"compiler\":");
    push_base64_json_str(&mut payload, &module)?;
    drop(module);
    payload.extend_from_slice(b",\"files\":[");
    let mut supplied = Vec::with_capacity(project_paths.len());
    let mut entry = None;
    for (index, (path, reference)) in project_paths.into_iter().enumerate() {
        let resource = context::byte_resource_for(&store.db, actor, &reference)?;
        let digest = resource.digest;
        let bytes = resource.bytes;
        if reference == input.reference {
            entry = Some(path.clone());
        }
        if index > 0 {
            payload.push(b',');
        }
        payload.extend_from_slice(b"{\"path\":");
        serde_json::to_writer(&mut payload, &path)?;
        payload.extend_from_slice(b",\"bytes\":");
        push_base64_json_str(&mut payload, &bytes)?;
        payload.push(b'}');
        let byte_len = bytes.len();
        drop(bytes);
        supplied.push(json!({
            "path": path,
            "reference": reference,
            "content": format!("object:{digest}"),
            "bytes": byte_len
        }));
    }
    let entry = entry.ok_or_else(|| failure("Missing project entry"))?;
    payload.extend_from_slice(b"],\"entry\":");
    serde_json::to_writer(&mut payload, &entry)?;
    payload.extend_from_slice(b",\"parameters\":");
    serde_json::to_writer(&mut payload, &input.parameters)?;
    payload.push(b'}');
    let mut run = worker(payload, &mut stopped).await?;
    let output = match run.as_object_mut().and_then(|r| r.remove("mesh")) {
        Some(Value::String(encoded)) => {
            let mut bytes = Vec::with_capacity(encoded.len() / 4 * 3 + 3);
            STANDARD.decode_vec(&encoded, &mut bytes)?;
            drop(encoded);
            Some(
                controlled(
                    async {
                        Ok(tokio::task::spawn_blocking(move || {
                            let geometry = measure(&bytes);
                            (bytes, geometry)
                        })
                        .await?)
                    },
                    &mut stopped,
                )
                .await?,
            )
        }
        None => None,
        _ => return Err(failure("Invalid mesh payload from the installed compiler")),
    };
    let messages = run["messages"]
        .as_array()
        .ok_or_else(|| failure("Missing compiler diagnostics"))?;
    let mut diag_bytes = 0usize;
    let mut str_count = 0usize;
    for item in messages {
        if let Some(s) = item.as_str() {
            diag_bytes = diag_bytes.saturating_add(s.len());
            str_count += 1;
        }
    }
    let mut diagnostic =
        String::with_capacity(diag_bytes.saturating_add(str_count.saturating_sub(1)));
    let mut warnings = Vec::new();
    let mut errors = Vec::new();
    let mut wrote_any = false;
    for s in messages.iter().filter_map(Value::as_str) {
        if wrote_any {
            diagnostic.push('\n');
        }
        diagnostic.push_str(s);
        wrote_any = true;
        if s.starts_with("WARNING:") || s.starts_with("EXPORT-WARNING:") {
            warnings.push(s);
        }
        if s.starts_with("ERROR:") || s.starts_with("Parser error") {
            errors.push(s);
        }
    }
    store.transaction(|db| {
        let log=store::put_bytes(db,"text/plain; charset=utf-8",diagnostic.as_bytes())?;
        let dependencies=run["dependencies"].as_str().map(|d|store::put_bytes(db,"text/plain; charset=utf-8",d.as_bytes())).transpose()?;
        let mut result=json!({"source":input.reference,"entry":entry,"files_supplied":supplied,"parameters":input.parameters,
            "installation":installed["installation"],"compiler_module":MODULE_OBJECT,"compiler_version":installed["record"]["compiler_version"],
            "host":run["node"],"host_executable":run["host_executable"],"worker_sha256":worker_sha256(),
            "node_options":run["node_options"],"environment_keys":run["environment_keys"],"compiler_arguments":run["compiler_arguments"],
            "exit_code":run["exit_code"],"worker_error":run["error"],"diagnostics":format!("object:{log}"),"warnings":warnings,"errors":errors,
            "dependencies":dependencies.map(|d|format!("object:{d}")),"success":false});
        if run["stderr_truncated"] == true {
            result["stderr_truncated"] = json!(true);
        }
        if run["messages_truncated"] == true {
            result["messages_truncated"] = json!(true);
        }
        if let Some(dropped) = run.get("messages_dropped").filter(|v| !v.is_null()) {
            result["messages_dropped"] = dropped.clone();
        }
        if let Some((bytes,geometry))=output {
            let digest=store::put_bytes(db,"model/stl",&bytes)?;
            result["mesh"]=json!(format!("object:{digest}"));result["bytes"]=json!(bytes.len());
            match geometry {
                Ok(geometry)=>{result["geometry"]=geometry;result["success"]=json!(run["exit_code"]==0 && run["error"].is_null() && errors.is_empty());}
                Err(error)=>result["mesh_error"]=json!(error.to_string()),
            }
        }
        Ok(result)
    })
}
