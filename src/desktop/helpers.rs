//! Immutable copies of one helper installation. Concurrent rebuilds cannot
//! replace the executable underneath an active desktop session.
use super::journal::{self, Binary, CodexPaths, Result, HELPERS};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

#[derive(Clone, Copy)]
pub enum StopSignal {
    Interrupt,
    Terminate,
}

pub type Cancel = Arc<AtomicBool>;
pub fn cancel() -> Cancel {
    Arc::new(AtomicBool::new(false))
}
#[derive(Clone)]
pub struct Helpers {
    copies: Arc<tempfile::TempDir>,
    pub installation: BTreeMap<String, Binary>,
}
#[derive(Clone)]
pub struct ResultFiles {
    helpers: Helpers,
    args: Vec<String>,
    pub revision: String,
}
impl ResultFiles {
    pub fn export(&self, _destination: &Path) -> Result<Value> {
        Err("Legacy session result export is no longer supported.".into())
    }
}
impl Helpers {
    pub fn discover(
        explicit: Option<&Path>,
        saved: Option<&BTreeMap<String, Binary>>,
        inspection: Option<&[String]>,
    ) -> Result<Self> {
        let _ = inspection;
        let checked = |candidate: Result<Self>| -> Result<Self> { candidate };
        if let Some(folder) = explicit {
            return checked(Self::from_folder(folder));
        }
        let mut errors = Vec::new();
        // Prefer the complete desktop bundle, but verify that it can inspect
        // this runtime before replacing the installation saved by its launcher.
        let exe = std::env::current_exe().map_err(journal::io)?;
        if let Some(folder) = exe
            .parent()
            .filter(|p| {
                HELPERS
                    .iter()
                    .all(|n| p.join(ai_personas::platform::helper_filename(n)).is_file())
            })
        {
            match checked(Self::from_folder(folder)) {
                Ok(helpers) => return Ok(helpers),
                Err(error) => errors.push(format!("Bundled helpers: {error}")),
            }
        }
        if let Some(mapping) = saved {
            match checked(Self::pin(mapping.clone())) {
                Ok(helpers) => return Ok(helpers),
                Err(error) => errors.push(format!("Saved helpers: {error}")),
            }
        }
        if let Some(path) = find_executable("ai-personas") {
            if let Some(folder) = path.parent() {
                match checked(Self::from_folder(folder)) {
                    Ok(helpers) => return Ok(helpers),
                    Err(error) => errors.push(format!("PATH helpers: {error}")),
                }
            }
        }
        if errors.is_empty() {
            Err("Runtime helpers were not found. Select the folder containing the four Personas helpers, or install the complete desktop bundle.".into())
        } else {
            Err(format!("No available helper installation could open this workspace. Select its matching helpers. {}", errors.join(" ")))
        }
    }
    fn from_folder(folder: &Path) -> Result<Self> {
        let mut mapping = BTreeMap::new();
        for name in HELPERS {
            let filename = ai_personas::platform::helper_filename(name);
            let path = ai_personas::platform::canonicalize(&folder.join(&filename))
                .map_err(|_| format!("The selected installation is missing {filename}."))?;
            mapping.insert(
                name.into(),
                Binary {
                    path: path.to_string_lossy().into_owned(),
                    sha256: String::new(),
                },
            );
        }
        Self::pin(mapping)
    }
    fn pin(mut mapping: BTreeMap<String, Binary>) -> Result<Self> {
        let copies = tempfile::Builder::new()
            .prefix("personas-helpers-")
            .tempdir()
            .map_err(journal::io)?;
        for name in HELPERS {
            let binary = mapping
                .get_mut(name)
                .ok_or("The saved helper installation is incomplete.")?;
            let path =
                ai_personas::platform::canonicalize(Path::new(&binary.path)).map_err(journal::io)?;
            let mut in_opts = OpenOptions::new();
            in_opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                in_opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
            }
            let mut input = in_opts.open(&path).map_err(journal::io)?;
            let before = input.metadata().map_err(journal::io)?;
            journal::require(
                ai_personas::platform::is_executable_file(&path),
                "A runtime helper is not an executable file.",
            )?;
            let target = copies.path().join(ai_personas::platform::helper_filename(name));
            let mut out_opts = OpenOptions::new();
            out_opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                out_opts.mode(0o700);
            }
            let mut output = out_opts.open(&target).map_err(journal::io)?;
            let mut sha = Sha256::new();
            let mut buf = [0u8; 65536];
            loop {
                let n = input.read(&mut buf).map_err(journal::io)?;
                if n == 0 {
                    break;
                }
                sha.update(&buf[..n]);
                output.write_all(&buf[..n]).map_err(journal::io)?;
            }
            let after = input.metadata().map_err(journal::io)?;
            journal::require(
                before.len() == after.len() && before.modified().ok() == after.modified().ok(),
                "Runtime helpers changed while loading. Retry after the build finishes.",
            )?;
            let digest = hex::encode(sha.finalize());
            journal::require(
                binary.sha256.is_empty() || binary.sha256 == digest,
                "Saved runtime helpers have changed. Select the complete installation to use.",
            )?;
            binary.sha256 = digest;
            output.sync_all().map_err(journal::io)?;
            drop(output);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(target, fs::Permissions::from_mode(0o500)).map_err(journal::io)?;
            }
        }
        Ok(Self {
            copies: Arc::new(copies),
            installation: mapping,
            snapshots: Arc::default(),
        })
    }
    pub fn call(&self, name: &str, args: &[String]) -> Result<Value> {
        self.call_events(name, args, None, |_| {})
    }
    pub fn result_files(&self, args: Vec<String>, revision: String) -> ResultFiles {
        ResultFiles { helpers: self.clone(), args, revision }
    }
    pub fn call_events(
        &self,
        name: &str,
        args: &[String],
        stop: Option<(Cancel, StopSignal)>,
        event: impl Fn(Value) + Send + 'static,
    ) -> Result<Value> {
        self.call_events_with_environment(name, args, stop, &std::collections::BTreeMap::new(), event)
    }
    pub fn call_events_with_environment(
        &self, name: &str, args: &[String], stop: Option<(Cancel, StopSignal)>,
        environment: &std::collections::BTreeMap<String, String>,
        event: impl Fn(Value) + Send + 'static,
    ) -> Result<Value> {
        journal::require(HELPERS.contains(&name), "Unknown runtime helper.")?;
        let mut cmd = Command::new(
            self.copies
                .path()
                .join(ai_personas::platform::helper_filename(name)),
        );
        cmd.args(args)
            .envs(environment)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        ai_personas::platform::configure_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|_| format!("Could not start {name}. Check the selected installation."))?;
        let stdout = child.stdout.take().ok_or("Helper output is unavailable.")?;
        let stderr = child
            .stderr
            .take()
            .ok_or("Helper diagnostics are unavailable.")?;
        let out = thread::spawn(move || {
            let mut bytes = vec![];
            BufReader::new(stdout)
                .read_to_end(&mut bytes)
                .map(|_| bytes)
        });
        let timings = std::env::var_os("AI_PERSONAS_RUNTIME_TIMINGS").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let err = thread::spawn(move || {
            let mut code = None;
            // Never retain or forward raw diagnostics: authentication libraries
            // can include sensitive material. Only project known event fields.
            for line in BufReader::new(stderr)
                .split(b'\n')
                .map_while(std::result::Result::ok)
            {
                if let Ok(value) = journal::decode(&line) {
                    // Preserve opt-in host timings across the helper boundary.
                    // Project only numeric/boolean fields and a bounded phase
                    // label: never forward raw helper or provider diagnostics.
                    if timings && value["schema"] == "runtime-phase-timing-v1" {
                        if let (Some(phase), Some(pid), Some(sequence), Some(elapsed), Some(ok)) = (
                            value["phase"].as_str().filter(|phase| phase.len() <= 96
                                && ["store.", "state.", "runtime.", "launch."].iter()
                                    .any(|prefix| phase.starts_with(prefix))
                                && phase.bytes().all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_')),
                            value["pid"].as_u64(), value["sequence"].as_u64(),
                            value["elapsed_ms"].as_f64().filter(|ms| ms.is_finite() && *ms >= 0.0),
                            value["ok"].as_bool(),
                        ) {
                            let _ = writeln!(std::io::stderr().lock(), "{}", serde_json::json!({"schema":"runtime-phase-timing-v1",
                                "phase":phase,"pid":pid,"sequence":sequence,"elapsed_ms":elapsed,"ok":ok}));
                        }
                    }
                    if value["event"] == "authorization" {
                        if let Some(url) = value["url"].as_str().filter(|s| {
                            url::Url::parse(s).is_ok_and(|u| {
                                u.scheme() == "https"
                                    && u.host_str().is_some()
                                    && u.username().is_empty()
                                    && u.password().is_none()
                            })
                        }) {
                            event(
                                serde_json::json!({"event":"authorization","url":url,"user_code":value["user_code"].as_str()}),
                            );
                        }
                    }
                    if let Some(s) = value["code"]
                        .as_str()
                        .filter(|s| s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
                    {
                        code = Some(s.to_owned());
                    }
                }
            }
            code
        });
        let mut signaled = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Err(e) => {
                    break Err(journal::io(e));
                }
                Ok(None) => {}
            }
            if let Some((cancel, signal)) = &stop {
                if !signaled && cancel.load(Ordering::Acquire) {
                    #[cfg(unix)]
                    {
                        let sig = match signal {
                            StopSignal::Interrupt => libc::SIGINT,
                            StopSignal::Terminate => libc::SIGTERM,
                        };
                        // SAFETY: try_wait established the owned child is live. The
                        // signal requests graceful recording; it is never a timeout.
                        if let Some(pid) = i32::try_from(child.id()).ok().filter(|&p| p > 1) {
                            unsafe { libc::kill(pid, sig) };
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = signal;
                        ai_personas::platform::kill_process_tree(&mut child);
                    }
                    signaled = true;
                }
            }
            thread::sleep(Duration::from_millis(25));
        };
        let raw = out
            .join()
            .map_err(|_| "Helper output reader failed.")?
            .map_err(journal::io)?;
        let code = err.join().map_err(|_| "Helper event reader failed.")?;
        if !status?.success() {
            return Err(if signaled {
                "The operation was interrupted. Its saved identity was retained.".into()
            } else {
                friendly(code.as_deref().unwrap_or("helper_unavailable"))
            });
        }
        let value = journal::decode(&raw)?;
        if name == "personas-provider" {
            journal::require(
                value["status"] == "ok",
                "The account helper returned an unexpected response.",
            )?;
            Ok(value["data"].clone())
        } else {
            Ok(value)
        }
    }
}
fn friendly(code: &str) -> String {
    let explanation=match code {
        "credential_unavailable"|"credential_expired"=>"Sign in to the selected account, then try again.",
        "catalogue_unavailable"=>"Available models could not be read. Check your Codex installation and login, then Refresh models. Manual model entry is also available.",
        "owner_busy"=>"Another session owns this runtime. Wait for it to finish, then Refresh.",
        "blocked"=>"The runtime cannot proceed from its current state. Review the task's activity and retained session outcome.",
        "key_conflict"=>"A saved request has different contents. Its identity was retained; it was not replaced.",
        "unauthorized"=>"The operator or account does not match this workspace. Select its original settings.",
        "invalid_request"=>"Check the entered values and the selected workspace.",
        _=>"The helper could not complete the operation. Saved progress is retained; Retry inspects it again.",
    };
    format!("{explanation} ({code})")
}
pub fn find_executable(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .flat_map(|p| ai_personas::platform::executable_candidates(&p, name))
        .find(|p| executable(p))
}
fn executable(p: &Path) -> bool {
    ai_personas::platform::is_executable_file(p)
}
pub fn codex(saved: Option<&CodexPaths>) -> Option<CodexPaths> {
    if let Some(saved) = saved {
        return Some(saved.clone());
    }
    let home = ai_personas::platform::home_dir()?;
    let mut paths = vec![];
    if let Some(p) = find_executable("codex") {
        paths.push(p)
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        let npm_dir = PathBuf::from(appdata).join("npm");
        paths.push(npm_dir.join("codex.cmd"));
        paths.extend(ai_personas::platform::executable_candidates(
            &npm_dir, "codex",
        ));
    }
    for relative in [
        ".local/bin",
        ".npm-global/bin",
        ".cargo/bin",
        ".codex/packages/standalone/current/bin",
    ] {
        paths.extend(ai_personas::platform::executable_candidates(
            &home.join(relative),
            "codex",
        ));
    }
    #[cfg(not(windows))]
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        paths.extend(ai_personas::platform::executable_candidates(
            Path::new(dir),
            "codex",
        ));
    }
    // Node version managers may not be initialized by a desktop login shell.
    if let Ok(versions) = fs::read_dir(home.join(".nvm/versions/node")) {
        let mut versions: Vec<_> = versions
            .flatten()
            .map(|v| v.path().join("bin"))
            .collect();
        versions.sort();
        versions.reverse();
        for dir in versions {
            paths.extend(ai_personas::platform::executable_candidates(&dir, "codex"));
        }
    }
    let executable = paths
        .into_iter()
        .find(|p| executable(p))
        .and_then(|p| ai_personas::platform::canonicalize(&p).ok())?;
    let state = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    Some(CodexPaths {
        executable: executable.to_string_lossy().into_owned(),
        host_home: home.to_string_lossy().into_owned(),
        codex_home: journal::expand(&state).to_string_lossy().into_owned(),
    })
}
pub fn codex_args(c: &CodexPaths) -> Vec<String> {
    vec![
        "--codex-executable".into(),
        c.executable.clone(),
        "--host-home".into(),
        c.host_home.clone(),
        "--codex-home".into(),
        c.codex_home.clone(),
    ]
}
