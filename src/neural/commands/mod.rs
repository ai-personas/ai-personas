//! Install portable commands and run them against an exact file tree.
//! Installations, executions and registered output assets have separate identities.
mod history;
mod wasi;
pub mod local;
pub use history::{history, history_for, History};
pub use wasi::worker as wasi_worker;

use super::{failure, store, workspace, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::Connection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const NGSPICE_URL: &str = "https://cdn.jsdelivr.net/npm/@o.z/ngspice-wasm@0.0.0/ngspice.js";
const NGSPICE_SHA: &str = "b285fc2d5b19135ed9b775ab41a6ceeb9bb75482bc6b3a44956cc6c959406b93";
const NGSPICE_WORKER: &str = include_str!("ngspice.mjs");
const PYTHON_URL: &str = "https://github.com/vmware-labs/webassembly-language-runtimes/releases/download/python%2F3.12.0%2B20231211-040d5a6/python-3.12.0.wasm";
const PYTHON_SHA: &str = "e5dc5a398b07b54ea8fdb503bf68fb583d533f10ec3f930963e02b9505f7a763";
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_WORKER_STREAM_BYTES: u64 = 64 * 1024 * 1024;
const MAX_INSTALL_DOWNLOAD_BYTES: usize = 128 * 1024 * 1024;
const INSTALL_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
pub(super) const MAX_COMMAND_TIMEOUT_SECONDS: u64 = 3_600;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, clap::ValueEnum, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Ngspice,
    Wasi,
    Python,
}

impl Engine {
    fn release(self) -> Option<(&'static str, &'static str, &'static str)> {
        match self {
            Self::Ngspice => Some(("ngspice-wasm-0.0.0", NGSPICE_SHA, NGSPICE_URL)),
            Self::Python => Some(("cpython-wasi-3.12.0", PYTHON_SHA, PYTHON_URL)),
            Self::Wasi => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, clap::Args)]
#[serde(deny_unknown_fields)]
pub struct Install {
    /// Portable sandboxed WASI/WASM engine for command.run: python (CPython 3.12 WASI with bundled stdlib), ngspice (WASM circuit simulator), or wasi (any retained WASI Preview 1 command). For general host or workspace packages and CLI tools, use command.local with directory:"workspace".
    #[arg(value_enum)]
    pub engine: Engine,
    /// Exact asset or object. Required for wasi. Optional matching offline copy for a published release.
    #[arg(long)]
    pub source: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Run {
    /// Exact installation revision from command.install or command.history.
    pub installation: String,
    /// Arguments after argv[0], each passed literally.
    #[serde(default)]
    pub arguments: Vec<String>,
    /// Relative project paths mapped to exact asset revisions or byte objects.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// Relative regular files to retain after the process finishes.
    #[serde(default)]
    pub outputs: Vec<String>,
    /// Optional exact asset or object for standard input. Otherwise the input is empty.
    pub stdin: Option<String>,
    /// Optional process deadline in seconds; omit for no deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

fn relative(path: &str) -> Result<()> {
    if path.is_empty()
        || path.contains(['\0', '\\', ':'])
        || path.split('/').any(|c| matches!(c, "" | "." | ".."))
    {
        return Err(failure(format!(
            "Choose a relative project file path: {path:?}"
        )));
    }
    let mut count = 0usize;
    for component in Path::new(path).components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(failure(format!(
                "Choose a relative project file path: {path:?}"
            )));
        }
        count += 1;
    }
    if count == 0 {
        return Err(failure(format!(
            "Choose a relative project file path: {path:?}"
        )));
    }
    Ok(())
}

pub(super) fn check_run_paths(arguments: &[String], inputs: &BTreeMap<String, String>, outputs: &[String]) -> Result<()> {
    let mut files = BTreeSet::new();
    for name in inputs.keys().chain(outputs) {
        relative(name)?;
        files.insert(Path::new(name));
    }
    for path in &files {
        if path
            .ancestors()
            .skip(1)
            .any(|parent| files.contains(parent))
        {
            return Err(failure("A project file cannot also be a directory"));
        }
    }
    if let Some(index) = arguments.iter().position(|s| s.contains('\0')) {
        return Err(failure(format!(
            "Command arguments[{index}] contains a NUL (\\0) byte, which OS argv cannot pass; pass binary or NUL-containing data via stdin_text or a file instead"
        )));
    }
    Ok(())
}

pub(super) fn validate_install(db: &Connection, input: &Install) -> Result<String> {
    match (input.engine.release(), input.source.as_deref()) {
        (Some((_, expected, _)), None) => Ok(expected.to_owned()),
        (None, None) => Err(failure("Select a retained WASI Preview 1 command module")),
        (release, Some(reference)) => {
            let digest = workspace::byte_digest(db, reference)?;
            if let Some((id, _, _)) = release.filter(|(_, expected, _)| digest != *expected) {
                return Err(failure(format!("The selected bytes differ from the published {id} module")));
            }
            Ok(digest)
        }
    }
}

fn installation(db: &Connection, reference: &str) -> Result<(store::Record, Engine, String)> {
    let record = store::exact(db, reference)?;
    if record.reference.kind != "installation" || record.body["format"] != "portable-command-v1" {
        return Err(failure(
            "Choose an exact portable command installation revision",
        ));
    }
    let engine: Engine = serde_json::from_value(record.body["engine"].clone())?;
    let digest = record.body["program"]
        .as_str()
        .and_then(|s| s.strip_prefix("object:"))
        .ok_or_else(|| failure("Installation has no recorded program"))?
        .to_owned();
    if let Some((id, _, _)) = engine.release().filter(|(_, expected, _)| digest != *expected) {
        return Err(failure(format!("The installation differs from the pinned {id} program")));
    }
    Ok((record, engine, digest))
}

pub(super) fn validate_run_timeout(timeout_seconds: Option<u64>) -> Result<()> {
    match timeout_seconds {
        Some(0) => Err(failure(
            "Choose a positive timeout_seconds or omit the deadline",
        )),
        Some(t) if t > MAX_COMMAND_TIMEOUT_SECONDS => Err(failure(format!(
            "command.run timeout_seconds must be at most {MAX_COMMAND_TIMEOUT_SECONDS} seconds (got {t})"
        ))),
        _ => Ok(()),
    }
}

pub(super) fn validate_run(db: &Connection, run: &Run) -> Result<()> {
    validate_run_timeout(run.timeout_seconds)?;
    check_run_paths(&run.arguments, &run.files, &run.outputs)?;
    installation(db, &run.installation)?;
    for reference in run.files.values().chain(&run.stdin) {
        workspace::byte_digest(db, reference)?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Invocation {
    program: String,
    name: String,
    arguments: Vec<String>,
    files: BTreeMap<String, String>,
    outputs: Vec<String>,
    stdin: String,
}

#[derive(Serialize)]
struct InvocationWire<'a> {
    program: &'a str,
    name: &'a str,
    arguments: &'a [String],
    files: &'a BTreeMap<String, String>,
    outputs: &'a [String],
    stdin: &'a str,
}

#[derive(Clone, Copy)]
struct ProgramSource<'a> {
    digest: &'a str,
    bytes: &'a [u8],
}

#[derive(Default, Serialize, Deserialize)]
struct Outcome {
    exit_code: Option<i32>,
    error: Option<String>,
    stdout: String,
    stderr: String,
    files: BTreeMap<String, String>,
    file_errors: BTreeMap<String, String>,
    host: Value,
}

struct CachedNgspice {
    worker_path: PathBuf,
    program_path: PathBuf,
    worker_allow_arg: String,
    program_allow_arg: String,
}

enum WorkerLaunch<'a> {
    CachedNgspice(&'a CachedNgspice),
    InlineNgspice,
    Wasi,
}

#[cfg(unix)]
fn ngspice_cache_uid_tag() -> String {
    crate::platform::effective_uid().to_string()
}

#[cfg(not(unix))]
fn ngspice_cache_uid_tag() -> String {
    let user = std::env::var_os("USERNAME")
        .or_else(|| std::env::var_os("USER"))
        .unwrap_or_default();
    let hash = crate::store::sha256_bytes(user.to_string_lossy().as_bytes());
    hash[..16].to_owned()
}

fn ensure_private_cache_dir(uid_tag: &str) -> Option<PathBuf> {
    let raw_temp = std::env::temp_dir();
    let base_temp = crate::platform::canonicalize(&raw_temp).ok()?;
    let base_meta = std::fs::symlink_metadata(&base_temp).ok()?;
    if crate::platform::is_reparse_or_symlink(&base_meta)
        || base_meta.file_type().is_symlink()
        || !base_meta.is_dir()
    {
        return None;
    }
    let cache_dir = base_temp.join(format!("ai-personas-ngspice-{uid_tag}"));
    let create_res = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            builder.create(&cache_dir)
        }
        #[cfg(not(unix))]
        {
            std::fs::DirBuilder::new().create(&cache_dir)
        }
    };
    match create_res {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    let meta = std::fs::symlink_metadata(&cache_dir).ok()?;
    if crate::platform::is_reparse_or_symlink(&meta)
        || meta.file_type().is_symlink()
        || !meta.is_dir()
    {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = crate::platform::effective_uid();
        if meta.uid() != euid {
            return None;
        }
        if (meta.mode() & 0o777) != 0o700 {
            std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(0o700)).ok()?;
        }
    }
    let canonical_dir = crate::platform::canonicalize(&cache_dir).ok()?;
    let verified = std::fs::symlink_metadata(&canonical_dir).ok()?;
    if crate::platform::is_reparse_or_symlink(&verified)
        || verified.file_type().is_symlink()
        || !verified.is_dir()
    {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = crate::platform::effective_uid();
        if verified.uid() != euid
            || (verified.mode() & 0o777) != 0o700
            || verified.dev() != meta.dev()
            || verified.ino() != meta.ino()
        {
            return None;
        }
    }
    Some(canonical_dir)
}

fn verify_cached_mjs_file(path: &Path, expected: &[u8]) -> bool {
    use std::io::Read;

    let Ok(link_meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if crate::platform::is_reparse_or_symlink(&link_meta)
        || link_meta.file_type().is_symlink()
        || !link_meta.is_file()
        || link_meta.len() != expected.len() as u64
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = crate::platform::effective_uid();
        if link_meta.uid() != euid || (link_meta.mode() & 0o077) != 0 {
            return false;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let Ok(file) = opts.open(path) else {
        return false;
    };
    let Ok(file_meta) = file.metadata() else {
        return false;
    };
    if !file_meta.is_file() || file_meta.len() != expected.len() as u64 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = crate::platform::effective_uid();
        if file_meta.uid() != euid
            || (file_meta.mode() & 0o077) != 0
            || file_meta.dev() != link_meta.dev()
            || file_meta.ino() != link_meta.ino()
        {
            return false;
        }
    }
    let mut actual = Vec::with_capacity(expected.len().saturating_add(1));
    let limit = (expected.len() as u64).saturating_add(1);
    if file.take(limit).read_to_end(&mut actual).is_err() {
        return false;
    }
    actual.as_slice() == expected
}

fn materialize_cached_mjs_file(
    cache_dir: &Path,
    file_name: &str,
    expected: &[u8],
) -> Option<PathBuf> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NONCE: AtomicU64 = AtomicU64::new(0);

    let target = cache_dir.join(file_name);
    if verify_cached_mjs_file(&target, expected) {
        return Some(target);
    }
    if let Ok(existing_meta) = std::fs::symlink_metadata(&target) {
        if existing_meta.is_dir() && !existing_meta.file_type().is_symlink() {
            return None;
        }
    }
    let pid = std::process::id();
    let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
    let staging = cache_dir.join(format!(".{file_name}.tmp.{pid}.{nonce}"));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&staging)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(expected)?;
        file.flush()?;
        drop(file);
        if let Err(err) = std::fs::rename(&staging, &target) {
            if verify_cached_mjs_file(&target, expected) {
                let _ = std::fs::remove_file(&staging);
                return Ok(());
            }
            if let Ok(existing_meta) = std::fs::symlink_metadata(&target) {
                if !existing_meta.is_dir() || existing_meta.file_type().is_symlink() {
                    let _ = std::fs::remove_file(&target);
                    return std::fs::rename(&staging, &target);
                }
            }
            return Err(err);
        }
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    verify_cached_mjs_file(&target, expected).then_some(target)
}

fn cached_ngspice_worker() -> Option<&'static (String, String)> {
    static WORKER: std::sync::OnceLock<Option<(String, String)>> = std::sync::OnceLock::new();
    WORKER
        .get_or_init(|| {
            const IMPORT_ANCHOR: &str = "import vm from \"node:vm\";\n";
            const INPUT_ANCHOR: &str =
                "const input = JSON.parse(Buffer.concat(chunks).toString(\"utf8\"));\n";
            const OPTIONS_ANCHOR: &str = "options: process.execArgv.slice(0, -1),";
            const PROGRAM_ANCHOR: &str =
                "Buffer.from(input.program,\"base64\").toString(\"utf8\")";
            for anchor in [IMPORT_ANCHOR, INPUT_ANCHOR, OPTIONS_ANCHOR, PROGRAM_ANCHOR] {
                if NGSPICE_WORKER.matches(anchor).count() != 1 {
                    return None;
                }
            }
            let script = NGSPICE_WORKER
                .replacen(
                    IMPORT_ANCHOR,
                    "import { readFileSync } from \"node:fs\";\nimport vm from \"node:vm\";\n",
                    1,
                )
                .replacen(
                    INPUT_ANCHOR,
                    "const input = JSON.parse(Buffer.concat(chunks).toString(\"utf8\"));\nconst programSource = input.program ? Buffer.from(input.program, \"base64\").toString(\"utf8\") : readFileSync(process.argv[2], \"utf8\");\n",
                    1,
                )
                .replacen(OPTIONS_ANCHOR, "options: process.execArgv,", 1)
                .replacen(PROGRAM_ANCHOR, "programSource", 1);
            let digest = crate::store::sha256_bytes(script.as_bytes());
            Some((script, digest))
        })
        .as_ref()
}

fn valid_node_permission_path(path: &Path) -> Option<&str> {
    let text = path.to_str()?;
    (!text.is_empty() && !text.contains([',', '*', '\0', '\n', '\r'])).then_some(text)
}

/// Materialize both the Node VM worker (`ngspice.mjs`) and the `6.88 MiB` ngspice JS bundle once
/// into private (`0o700` on Unix, symlink-rejected) content-addressed `.mjs` files keyed by
/// UID + SHA-256 in `std::env::temp_dir()`, avoiding `9.17 MiB` Base64 encoding and `stdin` piping
/// on every run. Returns `None` on any validation or filesystem issue so callers seamlessly fall
/// back to inline `-e` execution.
fn materialize_ngspice_cache(
    program_bytes: &[u8],
    program_sha256: &str,
) -> Option<CachedNgspice> {
    if program_bytes.is_empty()
        || std::str::from_utf8(program_bytes).is_err()
        || program_sha256.len() != 64
        || !program_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let (worker_script, worker_sha256) = cached_ngspice_worker()?;
    let uid_tag = ngspice_cache_uid_tag();
    let cache_dir = ensure_private_cache_dir(&uid_tag)?;
    let worker_name = format!("ngspice-worker-{uid_tag}-{worker_sha256}.mjs");
    let program_name = format!("ngspice-{uid_tag}-{program_sha256}.mjs");
    let worker_path =
        materialize_cached_mjs_file(&cache_dir, &worker_name, worker_script.as_bytes())?;
    let program_path = materialize_cached_mjs_file(&cache_dir, &program_name, program_bytes)?;
    let worker_str = valid_node_permission_path(&worker_path)?;
    let program_str = valid_node_permission_path(&program_path)?;
    Some(CachedNgspice {
        worker_allow_arg: format!("--allow-fs-read={worker_str}"),
        program_allow_arg: format!("--allow-fs-read={program_str}"),
        worker_path,
        program_path,
    })
}

fn is_cached_ngspice_launch_error(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    [
        "ERR_ACCESS_DENIED",
        "ERR_MODULE_NOT_FOUND",
        "ERR_INVALID_MODULE_SPECIFIER",
        "ERR_UNSUPPORTED_ESM_URL_SCHEME",
        "ERR_INVALID_ARG_VALUE",
        "bad option",
        "ENOENT",
        "EACCES",
        "EPERM",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

async fn run_worker_attempt(
    executable: &Path,
    launch: WorkerLaunch<'_>,
    input: &[u8],
) -> Result<Option<Outcome>> {
    // The parent owns the scratch directory through cancellation. Both workers
    // consume their input over pipes and report only requested output bytes.
    let scratch = tempfile::tempdir()?;
    let mut command = tokio::process::Command::new(executable);
    crate::platform::configure_tokio_no_window(&mut command);
    match launch {
        WorkerLaunch::CachedNgspice(cached) => {
            command.args([
                "--permission",
                &cached.worker_allow_arg,
                &cached.program_allow_arg,
                "--no-warnings",
                "--experimental-vm-modules",
            ]);
            command.arg(&cached.worker_path);
            command.arg(&cached.program_path);
        }
        WorkerLaunch::InlineNgspice => {
            command.args([
                "--permission",
                "--no-warnings",
                "--experimental-vm-modules",
                "--input-type=module",
                "-e",
                NGSPICE_WORKER,
            ]);
        }
        WorkerLaunch::Wasi => {
            command.arg("--wasi-worker");
        }
    }
    command.env_clear();
    #[cfg(windows)]
    for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Some(val) = std::env::var_os(key) {
            command.env(key, val);
        }
    }
    let mut child = command
        .current_dir(scratch.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| failure("Missing command worker input"))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| failure("Missing command worker stdout"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| failure("Missing command worker stderr"))?;
    let writer = async move {
        let res = stdin.write_all(input).await;
        drop(stdin);
        res
    };
    let read_stdout = async move {
        let mut buf = Vec::new();
        let mut limited = stdout_pipe.take(MAX_WORKER_STREAM_BYTES + 1);
        limited.read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    };
    let read_stderr = async move {
        let mut buf = Vec::new();
        let mut limited = stderr_pipe.take(MAX_WORKER_STREAM_BYTES + 1);
        limited.read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    };
    let (sent, stdout_res, stderr_res, status_res) =
        tokio::join!(writer, read_stdout, read_stderr, child.wait());
    let status = status_res?;
    let stdout = stdout_res?;
    let stderr = stderr_res?;
    if (stdout.len() as u64) > MAX_WORKER_STREAM_BYTES {
        return Err(failure(format!(
            "Command worker stdout exceeded {} MiB cap",
            MAX_WORKER_STREAM_BYTES / (1024 * 1024)
        )));
    }
    if (stderr.len() as u64) > MAX_WORKER_STREAM_BYTES {
        return Err(failure(format!(
            "Command worker stderr exceeded {} MiB cap",
            MAX_WORKER_STREAM_BYTES / (1024 * 1024)
        )));
    }
    if !status.success() {
        if matches!(launch, WorkerLaunch::CachedNgspice(_))
            && is_cached_ngspice_launch_error(&stderr)
        {
            return Ok(None);
        }
        return Err(failure(format!(
            "Command worker exited with {}: {}",
            status,
            String::from_utf8_lossy(&stderr)
        )));
    }
    sent?;
    Ok(Some(serde_json::from_slice(&stdout)?))
}

async fn execute_worker(
    engine: Engine,
    executable: &Path,
    program: ProgramSource<'_>,
    payload: &Invocation,
    cached_ngspice: Option<&CachedNgspice>,
) -> Result<Outcome> {
    if let Some(cached) = cached_ngspice {
        let cached_input = serde_json::to_vec(&InvocationWire {
            program: "",
            name: &payload.name,
            arguments: &payload.arguments,
            files: &payload.files,
            outputs: &payload.outputs,
            stdin: &payload.stdin,
        })?;
        if let Some(outcome) =
            run_worker_attempt(executable, WorkerLaunch::CachedNgspice(cached), &cached_input)
                .await?
        {
            return Ok(outcome);
        }
    }
    let encoded_program = if payload.program.is_empty() {
        STANDARD.encode(program.bytes)
    } else {
        payload.program.clone()
    };
    let fallback_input = serde_json::to_vec(&InvocationWire {
        program: &encoded_program,
        name: &payload.name,
        arguments: &payload.arguments,
        files: &payload.files,
        outputs: &payload.outputs,
        stdin: &payload.stdin,
    })?;
    let launch = match engine {
        Engine::Ngspice => WorkerLaunch::InlineNgspice,
        Engine::Python | Engine::Wasi => WorkerLaunch::Wasi,
    };
    run_worker_attempt(executable, launch, &fallback_input)
        .await?
        .ok_or_else(|| failure("Command worker fallback did not produce an outcome"))
}

async fn execute(
    engine: Engine,
    program: ProgramSource<'_>,
    payload: &Invocation,
    timeout: Option<Duration>,
    stopped: &mut impl FnMut() -> bool,
) -> Result<Outcome> {
    let executable = match engine {
        Engine::Ngspice => workspace::node_executable()?,
        #[cfg(target_os = "linux")]
        Engine::Python | Engine::Wasi => PathBuf::from("/proc/self/exe"),
        #[cfg(not(target_os = "linux"))]
        Engine::Python | Engine::Wasi => std::env::current_exe()?,
    };
    let host_path = crate::platform::canonicalize(&executable)
        .unwrap_or_else(|_| executable.clone());
    let cached_ngspice = if engine == Engine::Ngspice {
        materialize_ngspice_cache(program.bytes, program.digest)
    } else {
        None
    };
    let mut result: Outcome = workspace::controlled(
        async {
            let fut = execute_worker(
                engine,
                &executable,
                program,
                payload,
                cached_ngspice.as_ref(),
            );
            match timeout {
                Some(limit) => tokio::time::timeout(limit, fut).await.map_err(|_| {
                    failure(format!(
                        "Command worker timed out after {}s",
                        limit.as_secs()
                    ))
                })?,
                None => fut.await,
            }
        },
        stopped,
    )
    .await?;
    result.host["executable"] = json!(host_path);
    if engine == Engine::Ngspice {
        result.host["worker_sha256"] = json!(crate::store::sha256_bytes(NGSPICE_WORKER.as_bytes()));
    }
    Ok(result)
}

pub async fn install(
    root: &Path,
    actor: &str,
    call: Option<&str>,
    input: &Install,
    operator_file: Option<&Path>,
    mut stopped: impl FnMut() -> bool,
) -> Result<Value> {
    let mut db = store::Store::open(root)?;
    let local = operator_file
        .map(|path| -> Result<Vec<u8>> {
            use std::io::Read;
            if call.is_some() || input.source.is_some() {
                return Err(failure("Choose one operator file or one retained source"));
            }
            let mut file = crate::platform::open_nonblocking_read(path)?;
            if !file.metadata()?.is_file() {
                return Err(failure("Choose a regular program file"));
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .transpose()?;
    let digest = match &local {
        Some(bytes) => {
            let digest = crate::store::sha256_bytes(bytes);
            if let Some((id, _, _)) = input.engine.release().filter(|(_, expected, _)| digest != *expected) {
                return Err(failure(format!("The file differs from the published {id} package")));
            }
            digest
        }
        None => validate_install(&db.db, input)?,
    };
    let id = input.engine.release().map_or_else(|| format!("wasi-{digest}"), |(id, _, _)| id.to_owned());
    let existing = |c: &Connection| -> Result<Option<Value>> {
        let Some(rec) = store::head(c, "installation", &id)? else {
            return Ok(None);
        };
        let (record, engine, stored) = installation(c, &rec.reference.handle())?;
        if stored != digest || engine != input.engine {
            return Err(failure("Conflicting retained installation"));
        }
        store::bytes(c, &stored)?;
        Ok(Some(
            json!({"installation":record.reference.handle(),"record":record.body,"already_installed":true}),
        ))
    };
    if let Some(result) = existing(&db.db)? {
        return Ok(result);
    }
    let local_source = format!("object:{digest}");
    let (bytes, source) = if let Some(bytes) = local {
        (bytes, local_source.as_str())
    } else if let Some(reference) = &input.source {
        (store::bytes(&db.db, &digest)?, reference.as_str())
    } else {
        let (_, _, url) = input.engine.release().ok_or_else(|| failure("No release source selected"))?;
        let bytes = workspace::controlled(
            async {
                let client = crate::http_fetch::client_builder_for_remote_https(
                    reqwest::Client::builder(),
                )
                .connect_timeout(Duration::from_secs(30))
                .read_timeout(Duration::from_secs(90))
                .timeout(INSTALL_DOWNLOAD_TIMEOUT)
                .build()?;
                let mut resp = client.get(url).send().await?.error_for_status()?;
                if resp
                    .content_length()
                    .is_some_and(|len| len > MAX_INSTALL_DOWNLOAD_BYTES as u64)
                {
                    return Err(failure(format!(
                        "Command package download exceeds {} MiB cap",
                        MAX_INSTALL_DOWNLOAD_BYTES / (1024 * 1024)
                    )));
                }
                let mut out = Vec::new();
                while let Some(chunk) = resp.chunk().await? {
                    let next = out.len().saturating_add(chunk.len());
                    if next > MAX_INSTALL_DOWNLOAD_BYTES {
                        return Err(failure(format!(
                            "Command package download exceeded {} MiB cap",
                            MAX_INSTALL_DOWNLOAD_BYTES / (1024 * 1024)
                        )));
                    }
                    out.try_reserve(chunk.len())?;
                    out.extend_from_slice(&chunk);
                }
                Ok(out)
            },
            &mut stopped,
        )
        .await?;
        (bytes, url)
    };
    if crate::store::sha256_bytes(&bytes) != digest {
        return Err(failure("Command package digest mismatch"));
    }
    let name = if input.engine == Engine::Wasi {
        input
            .source
            .as_deref()
            .filter(|r| r.starts_with("asset:"))
            .map(|r| store::exact(&db.db, r))
            .transpose()?
            .and_then(|r| {
                r.body["path"]
                    .as_str()
                    .and_then(|s| Path::new(s).file_name())
                    .and_then(|s| s.to_str())
                    .map(str::to_owned)
            })
            .or_else(|| {
                operator_file
                    .and_then(|p| p.file_name()?.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "command.wasm".into())
    } else if input.engine == Engine::Python {
        "python".into()
    } else {
        "ngspice".into()
    };
    let probe = match input.engine {
        Engine::Wasi => wasi::validate(&bytes)?,
        Engine::Ngspice | Engine::Python => {
            let (arg, marker) = if input.engine == Engine::Python {
                ("--version", "Python 3.12.0")
            } else {
                ("-v", "ngspice-")
            };
            let report = execute(
                input.engine,
                ProgramSource {
                    digest: &digest,
                    bytes: &bytes,
                },
                &Invocation {
                    program: String::new(),
                    name: name.clone(),
                    arguments: vec![arg.into()],
                    files: BTreeMap::new(),
                    outputs: vec![],
                    stdin: String::new(),
                },
                Some(PROBE_TIMEOUT),
                &mut stopped,
            )
            .await?;
            let stdout = String::from_utf8(STANDARD.decode(report.stdout)?)?;
            let version = stdout.lines().find(|line| line.contains(marker));
            if report.exit_code != Some(0) || report.error.is_some() || version.is_none() {
                return Err(failure(format!(
                    "{name} version probe failed: {:?} {}",
                    report.error, stdout
                )));
            }
            json!({"kind":"executed_version","arguments":[arg],"exit_code":report.exit_code,"version":version,"stdout":stdout,
                "stderr":String::from_utf8_lossy(&STANDARD.decode(report.stderr)?),"host":report.host})
        }
    };
    db.transaction(|c|{
        if let Some(result)=existing(c)? {return Ok(result);}
        let program=store::put_bytes(c,if input.engine==Engine::Ngspice{"text/javascript"}else if bytes.starts_with(b"\0asm"){"application/wasm"}else{"text/plain"},&bytes)?;
        let body=json!({"format":"portable-command-v1","engine":input.engine,"name":name,"program":format!("object:{program}"),
            "bytes":bytes.len(),"source":source,"installed_by":actor,"origin":if call.is_some(){"persona"}else{"operator"},
            "invocation":call,"operator_file":operator_file,"installed_at":super::now(),"probe":probe});
        let reference=store::write(c,"installation",&id,0,&body,call)?;
        Ok(json!({"installation":reference.handle(),"record":body,"already_installed":false}))
    })
}

#[derive(Clone, Serialize)]
pub struct Origin<'a> {
    pub actor: &'a str,
    pub work: Option<&'a str>,
    pub invocation: Option<&'a str>,
    /// The persona operation ID or an explicit operator request ID.
    pub operation: Option<&'a str>,
}

fn content(db: &Connection, actor: Option<&str>, reference: &str) -> Result<(String, Vec<u8>)> {
    let resource = super::context::byte_resource_for(db, actor, reference)?;
    Ok((resource.digest, resource.bytes))
}

fn stored_output(db: &Connection, encoded: &str) -> Result<Value> {
    let bytes = STANDARD.decode(encoded)?;
    store_output_bytes(db, &bytes)
}

fn stored_redacted_stream(
    db: &Connection,
    encoded: &str,
    live: &crate::secret_hygiene::LiveSecretSet,
) -> Result<Value> {
    let bytes = STANDARD.decode(encoded)?;
    let (redacted_bytes, redacted_count) = local::redact_bytes_preserving_binary(&bytes, live);
    if redacted_count > 0 {
        let mut val = store_output_bytes(db, &redacted_bytes)?;
        val["secrets_redacted"] = json!(true);
        val["redacted"] = json!(true);
        val["redacted_secret_count"] = json!(redacted_count);
        return Ok(val);
    }
    store_output_bytes(db, &bytes)
}

fn store_output_bytes(db: &Connection, bytes: &[u8]) -> Result<Value> {
    let media = if std::str::from_utf8(bytes).is_ok() {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    };
    let digest = store::put_bytes(db, media, bytes)?;
    Ok(json!({"object":format!("object:{digest}"),"bytes":bytes.len()}))
}

pub async fn run(
    root: &Path,
    origin: Origin<'_>,
    input: &Run,
    mut stopped: impl FnMut() -> bool,
) -> Result<Value> {
    let wall_started = Instant::now();
    let mut db = store::Store::open(root)?;
    validate_run(&db.db, input)?;
    let (record, engine, digest) = installation(&db.db, &input.installation)?;
    let id = if origin.operation.is_some() {
        format!(
            "command-{}",
            crate::store::sha256_bytes(&serde_json::to_vec(&origin)?)
        )
    } else {
        super::id("command")?
    };
    let live_secrets = crate::secret_hygiene::collect_live_secrets_for_db(&db.db, &[]);
    let redacted_arguments: Vec<String> = input
        .arguments
        .iter()
        .map(|arg| crate::secret_hygiene::redact_text(arg, &live_secrets).text)
        .collect();
    let mut intent = serde_json::to_value(input)?;
    intent["arguments"] = json!(redacted_arguments);
    let existing = |c: &Connection| -> Result<Option<Value>> {
        let Some(r) = store::head(c, "command_run", &id)? else {
            return Ok(None);
        };
        if r.body["intent"] != intent {
            return Err(failure(
                "This command request ID already names a different invocation",
            ));
        }
        Ok(Some(
            json!({"receipt":r.reference.handle(),"result":r.body}),
        ))
    };
    if let Some(previous) = existing(&db.db)? {
        return Ok(previous);
    }
    let actor_scope = if origin.invocation.is_some() || origin.work.is_some() {
        Some(origin.actor)
    } else {
        None
    };
    let mut files = BTreeMap::new();
    let mut mounted = BTreeMap::new();
    for (name, reference) in &input.files {
        let (digest, bytes) = content(&db.db, actor_scope, reference)?;
        files.insert(name.clone(), STANDARD.encode(&bytes));
        mounted.insert(
            name,
            json!({"reference":reference,"object":format!("object:{digest}"),"bytes":bytes.len()}),
        );
    }
    let (stdin, stdin_source) = if let Some(reference) = &input.stdin {
        let (digest, bytes) = content(&db.db, actor_scope, reference)?;
        (
            STANDARD.encode(&bytes),
            json!({"reference":reference,"object":format!("object:{digest}"),"bytes":bytes.len()}),
        )
    } else {
        (String::new(), Value::Null)
    };
    let program_bytes = store::bytes_arc(&db.db, &digest)?;
    let invocation = Invocation {
        program: String::new(),
        name: record.body["name"]
            .as_str()
            .ok_or_else(|| failure("Installation lacks a command name"))?
            .to_owned(),
        arguments: input.arguments.clone(),
        files,
        outputs: input.outputs.clone(),
        stdin,
    };
    let started = super::now();
    let run = execute(
        engine,
        ProgramSource {
            digest: &digest,
            bytes: &program_bytes,
        },
        &invocation,
        input.timeout_seconds.map(Duration::from_secs),
        &mut stopped,
    )
    .await?;
    db.transaction(|c|{
        if let Some(previous)=existing(c)? {return Ok(previous);}
        let mut outputs=BTreeMap::new();
        for (name,data) in &run.files {
            if !input.outputs.contains(name) {return Err(failure("Worker returned an unrequested output"));}
            outputs.insert(name,stored_output(c,data)?);
        }
        let missing:Vec<_>=input.outputs.iter().filter(|name| !outputs.contains_key(name)).collect();
        let process_succeeded=run.exit_code==Some(0)&&run.error.is_none();
        let redacted_error = run
            .error
            .as_deref()
            .map(|e| crate::secret_hygiene::redact_text(e, &live_secrets).text);
        let redacted_file_errors: BTreeMap<String, String> = run
            .file_errors
            .iter()
            .map(|(k, v)| (k.clone(), crate::secret_hygiene::redact_text(v, &live_secrets).text))
            .collect();
        let elapsed_ms = u64::try_from(wall_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let body=json!({"format":"portable-command-run-v1","origin":if origin.invocation.is_some(){"persona"}else{"operator"},
            "actor":origin.actor,"work":origin.work,"invocation":origin.invocation,"operation":origin.operation,
            "intent":intent,"installation":input.installation,"program":format!("object:{digest}"),"engine":engine,
            "argv0":invocation.name,"arguments":redacted_arguments,"files_supplied":mounted,"stdin":stdin_source,
            "outputs":outputs,"missing_outputs":missing,"file_errors":redacted_file_errors,
            "stdout":stored_redacted_stream(c,&run.stdout,&live_secrets)?,
            "stderr":stored_redacted_stream(c,&run.stderr,&live_secrets)?,
            "host":run.host,"exit_code":run.exit_code,"error":redacted_error,
            "started":started,"finished":super::now(),"elapsed_ms":elapsed_ms,"process_succeeded":process_succeeded,
            "outputs_complete":missing.is_empty(),"success":process_succeeded&&missing.is_empty()});
        let r=store::write(c,"command_run",&id,0,&body,origin.invocation)?;
        Ok(json!({"receipt":r.handle(),"result":body}))
    })
}
