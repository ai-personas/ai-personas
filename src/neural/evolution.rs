//! Two-Layer Self-Recursive Evolution Forge (`src/neural/evolution.rs`).
//!
//! - Out-of-tree `git worktree` isolation with `Drop` cleanup guard.
//! - Online consistent WAL database snapshotting via `rusqlite::backup::Backup` + `PRAGMA quick_check`
//!   (never raw `fs::copy` on active WAL databases).
//! - Exact CI compile gate (`RUSTFLAGS="-D warnings" cargo check --locked --release --features desktop --bins`
//!   and `cargo check --locked --release --bins`).
//! - Deterministic `forge-verify --shadow-db <path>` canary verification.
//! - Circuit breakers (max 1 failed retry per fingerprint / 24h, max 3 PRs/day) and atomic
//!   `personas-desktop` -> `personas-desktop.prev` swap with 15-second rollback helper.

use super::protocol;
use rusqlite::{backup::Backup, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_FORGE_PRS_PER_DAY: usize = 3;
pub const MAX_FAILED_RETRIES_PER_FINGERPRINT_24H: usize = 1;
pub const BINARY_HEALTH_WATCHDOG_SECS: u64 = 15;

/// Constitutional Tier-B protected paths that autonomous Level-2 self-evolution may NEVER
/// modify without explicit out-of-band human PR review.
pub const PROTECTED_CONSTITUTIONAL_PREFIXES: &[&str] = &[
    "src/neural/evolution.rs",
    "src/secret_hygiene.rs",
    "src/auth/",
    "src/neural/workcell.rs",
    "src/neural/mcp_gateway.rs",
    "src/neural/vault.rs",
    "src/neural/homeostasis.rs",
    "src/neural/connection.rs",
    "src/neural/platform_key.rs",
    "src/neural/bootstrap.rs",
    "src/neural/mod.rs",
    "src/neural/commands/",
    "src/protocol/acp.rs",
    "src/persona_model.rs",
    "src/persona_model/",
    "src/host_command.rs",
    "src/platform.rs",
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
    ".github/",
    ".cargo/",
];

fn normalize_constitutional_path(raw: &str) -> Result<(String, bool), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("constitutional firewall blocks empty path entry".to_owned());
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(format!(
            "constitutional firewall blocks path containing NUL or control characters: {raw:?}"
        ));
    }
    if trimmed.starts_with('"') || trimmed.ends_with('"') {
        return Err(format!(
            "constitutional firewall blocks quoted/ambiguous path '{trimmed}'"
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(format!(
            "constitutional firewall blocks absolute path '{trimmed}'"
        ));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "constitutional firewall blocks drive-qualified path '{trimmed}'"
        ));
    }
    let slashed = trimmed.replace('\\', "/");
    let mut components: Vec<String> = Vec::new();
    let mut saw_parent_dir = false;
    for part in slashed.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                saw_parent_dir = true;
                if components.pop().is_none() {
                    return Err(format!(
                        "constitutional firewall blocks parent-directory traversal '{trimmed}'"
                    ));
                }
            }
            other => components.push(other.to_ascii_lowercase()),
        }
    }
    if components.is_empty() {
        return Err(format!(
            "constitutional firewall blocks empty normalized path '{trimmed}'"
        ));
    }
    Ok((components.join("/"), saw_parent_dir))
}

pub fn assert_patch_respects_constitutional_firewall(changed_paths: &[String]) -> Result<(), String> {
    for raw in changed_paths {
        let (norm, saw_parent_dir) = normalize_constitutional_path(raw)?;
        for prefix in PROTECTED_CONSTITUTIONAL_PREFIXES {
            let prefix_lower = prefix.to_ascii_lowercase();
            let matched = if let Some(dir_stem) = prefix_lower.strip_suffix('/') {
                norm == dir_stem || norm.starts_with(&prefix_lower)
            } else {
                norm == prefix_lower
            };
            if matched {
                return Err(format!(
                    "constitutional firewall blocks autonomous modification of protected path '{norm}' (requires human PR review)"
                ));
            }
        }
        if saw_parent_dir {
            return Err(format!(
                "constitutional firewall blocks parent-directory traversal in path '{raw}'"
            ));
        }
    }
    Ok(())
}

/// Isolated out-of-tree git worktree for candidate self-evolution patches.
/// Automatically removes the worktree and temporary branch on `Drop`.
pub struct EvolutionWorktree {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch_name: String,
    _temp_parent: Option<tempfile::TempDir>,
}

impl EvolutionWorktree {
    pub fn create(repo_root: &Path, id: &str, slug: &str) -> Result<Self, String> {
        if id.is_empty()
            || id.len() > 48
            || id.starts_with('-')
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(format!(
                "invalid evolution worktree id '{id}': must match ^[A-Za-z0-9][A-Za-z0-9_-]{{0,47}}$"
            ));
        }
        let clean_slug: String = slug
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
            .take(32)
            .collect();
        let branch_name = format!("evolve/{id}-{clean_slug}");
        let temp_parent = tempfile::Builder::new()
            .prefix(&format!("ai-personas-evo-{id}-"))
            .tempdir()
            .map_err(|e| format!("failed to create private evolution worktree dir: {e}"))?;
        let worktree_path = temp_parent.path().join("wt");
        let status = Command::new("git")
            .current_dir(repo_root)
            .args(["worktree", "add", "-b", &branch_name, "--"])
            .arg(&worktree_path)
            .arg("HEAD")
            .status()
            .map_err(|e| format!("failed to spawn git worktree add: {e}"))?;
        if !status.success() {
            return Err(format!("git worktree add failed with status {status}"));
        }
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            worktree_path,
            branch_name,
            _temp_parent: Some(temp_parent),
        })
    }
}

impl Drop for EvolutionWorktree {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .current_dir(&self.repo_root)
            .args(["worktree", "remove", "--force", "--"])
            .arg(&self.worktree_path)
            .status();
        let _ = Command::new("git")
            .current_dir(&self.repo_root)
            .args(["branch", "-D", "--", &self.branch_name])
            .status();
    }
}

fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Online consistent snapshot of an active WAL `neural.sqlite` database using
/// `rusqlite::backup::Backup` followed by `PRAGMA quick_check`. Never uses `fs::copy`
/// or `?immutable=1` (which ignores `-wal` and produces stale/torn snapshots).
pub fn snapshot_wal_database(src_db_path: &Path, dst_db_path: &Path) -> Result<(), String> {
    let result = (|| -> Result<(), String> {
        let src = Connection::open_with_flags(src_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("open source WAL db failed: {e}"))?;
        let _ = src.busy_timeout(std::time::Duration::from_secs(10));
        let mut dst = Connection::open(dst_db_path)
            .map_err(|e| format!("open destination shadow db failed: {e}"))?;
        let _ = dst.busy_timeout(std::time::Duration::from_secs(10));
        {
            let backup = Backup::new(&src, &mut dst)
                .map_err(|e| format!("rusqlite Backup::new failed: {e}"))?;
            let mut busy_retries = 0usize;
            loop {
                match backup
                    .step(128)
                    .map_err(|e| format!("rusqlite Backup::step failed: {e}"))?
                {
                    rusqlite::backup::StepResult::Done => break,
                    rusqlite::backup::StepResult::Busy | rusqlite::backup::StepResult::Locked => {
                        busy_retries += 1;
                        if busy_retries > 200 {
                            return Err(
                                "timed out waiting for consistent WAL backup snapshot".to_owned(),
                            );
                        }
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    rusqlite::backup::StepResult::More => {
                        busy_retries = 0;
                    }
                    _ => {
                        busy_retries = 0;
                    }
                }
            }
        }
        let check: String = dst
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .map_err(|e| format!("shadow db PRAGMA quick_check failed: {e}"))?;
        if check != "ok" {
            return Err(format!("shadow db integrity check failed: {check}"));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(dst_db_path);
        let _ = std::fs::remove_file(append_path_suffix(dst_db_path, "-wal"));
        let _ = std::fs::remove_file(append_path_suffix(dst_db_path, "-shm"));
    }
    result
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForgeVerifyReport {
    pub shadow_db: PathBuf,
    pub quick_check: String,
    pub store_format: String,
    pub required_tables_ok: bool,
    pub decision_v5_schema_ok: bool,
    pub active_invocations: i64,
}

fn open_readonly_sqlite(path: &Path) -> Result<Connection, String> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("failed to open shadow db {}: {e}", path.display()))?;
    let _ = db.busy_timeout(std::time::Duration::from_secs(5));
    Ok(db)
}

/// Deterministic `ai-personas forge-verify --shadow-db <path>` verification gate.
pub fn forge_verify_shadow_db(shadow_db_path: &Path) -> Result<ForgeVerifyReport, String> {
    let db = open_readonly_sqlite(shadow_db_path)?;
    let quick_check: String = db
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|e| format!("PRAGMA quick_check failed: {e}"))?;
    if quick_check != "ok" {
        return Err(format!("shadow db quick_check returned '{quick_check}'"));
    }

    let store_format: String = db
        .query_row(
            "SELECT value FROM metadata WHERE key='format'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("failed to read metadata.format: {e}"))?;
    if store_format != "neural-runtime-v3" {
        return Err(format!(
            "expected store format 'neural-runtime-v3', found '{store_format}'"
        ));
    }

    let required = [
        "enrolled_pools",
        "quota_windows",
        "probed_capabilities",
        "delegated_tasks",
        "delegated_consultations",
    ];
    let mut missing = Vec::new();
    for tbl in required {
        let exists: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [tbl],
                |r| r.get(0),
            )
            .map_err(|e| format!("sqlite_master check failed: {e}"))?;
        if exists == 0 {
            missing.push(tbl);
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "shadow db missing required v3 tables: {}",
            missing.join(", ")
        ));
    }

    let active_invocations: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM invocations WHERE state IN ('prepared','dispatched','responded')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("active invocations query failed: {e}"))?;

    // Verify DecisionV5 schema generation succeeds deterministically.
    let schema = protocol::decision_schema(true).map_err(|e| e.to_string())?;
    let decision_v5_schema_ok = schema
        .pointer("/properties/version")
        .is_some();
    if !decision_v5_schema_ok {
        return Err("DecisionV5 schema verification failed".to_owned());
    }

    Ok(ForgeVerifyReport {
        shadow_db: shadow_db_path.to_path_buf(),
        quick_check,
        store_format,
        required_tables_ok: true,
        decision_v5_schema_ok,
        active_invocations,
    })
}

/// Run the exact `.github/workflows/ci.yml` compile & test gates inside an isolated evolution worktree
/// with host secrets scrubbed from the build environment.
pub fn run_ci_compile_gate(worktree_dir: &Path) -> Result<(), String> {
    let gates: &[&[&str]] = &[
        &["check", "--locked", "--release", "--features", "desktop", "--bins"],
        &["check", "--locked", "--release", "--bins"],
        &["test", "--locked", "--lib"],
    ];
    let clean_env = crate::host_command::command_environment();
    for args in gates {
        let status = Command::new("cargo")
            .current_dir(worktree_dir)
            .env_clear()
            .envs(clean_env.iter().map(|(k, v)| (k, v)))
            .env("RUSTFLAGS", "-D warnings")
            .args(*args)
            .status()
            .map_err(|e| format!("failed to run cargo {}: {e}", args.join(" ")))?;
        if !status.success() {
            return Err(format!(
                "CI gate `cargo {}` failed with status {status}",
                args.join(" ")
            ));
        }
    }
    Ok(())
}

/// Circuit breaker preventing runaway self-evolution retries or PR spam.
#[derive(Clone, Debug, Default)]
pub struct ForgeCircuitBreaker {
    pub failed_attempts_by_fingerprint: BTreeMap<String, Vec<u64>>,
    pub pr_timestamps_unix: Vec<u64>,
}

impl ForgeCircuitBreaker {
    pub fn can_attempt(&self, fingerprint: &str, now_unix: u64) -> Result<(), String> {
        let cutoff = now_unix.saturating_sub(86_400);
        let prs_24h = self
            .pr_timestamps_unix
            .iter()
            .filter(|&&ts| ts >= cutoff)
            .count();
        if prs_24h >= MAX_FORGE_PRS_PER_DAY {
            return Err(format!(
                "forge daily PR cap reached ({prs_24h}/{MAX_FORGE_PRS_PER_DAY} in 24h)"
            ));
        }
        let retries_24h = self
            .failed_attempts_by_fingerprint
            .get(fingerprint)
            .map(|v| v.iter().filter(|&&ts| ts >= cutoff).count())
            .unwrap_or(0);
        if retries_24h >= MAX_FAILED_RETRIES_PER_FINGERPRINT_24H {
            return Err(format!(
                "forge fingerprint '{fingerprint}' already exhausted retry budget in 24h"
            ));
        }
        Ok(())
    }
}

fn prev_binary_path(current_bin: &Path) -> PathBuf {
    append_path_suffix(current_bin, ".prev")
}

fn parent_dir_or_dot(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) {
    let parent = parent_dir_or_dot(path);
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) {}

static SWAP_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_sibling_temp_path(target: &Path, tag: &str) -> PathBuf {
    let parent = parent_dir_or_dot(target);
    let base = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bin");
    let seq = SWAP_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{base}.{tag}.{}.{seq}.tmp", std::process::id()))
}

fn stage_copy_in_dir(
    src: &Path,
    parent: &Path,
    tag: &str,
) -> std::io::Result<tempfile::NamedTempFile> {
    let mut from = std::fs::File::open(src)?;
    let perms = from.metadata()?.permissions();
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".{tag}-"))
        .suffix(".tmp")
        .tempfile_in(parent)?;
    std::io::copy(&mut from, tmp.as_file_mut())?;
    let _ = tmp.as_file().set_permissions(perms);
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

#[cfg(not(windows))]
enum PrevStage {
    HardLink(PathBuf),
    TempFile(tempfile::NamedTempFile),
}

#[cfg(not(windows))]
impl PrevStage {
    fn stage(current_bin: &Path, parent: &Path) -> std::io::Result<Self> {
        let link_path = unique_sibling_temp_path(current_bin, "prev");
        if std::fs::hard_link(current_bin, &link_path).is_ok() {
            Ok(Self::HardLink(link_path))
        } else {
            Ok(Self::TempFile(stage_copy_in_dir(
                current_bin,
                parent,
                "bin-prev",
            )?))
        }
    }

    fn commit(self, dst: &Path) -> std::io::Result<()> {
        match self {
            Self::HardLink(path) => {
                if let Err(err) = std::fs::rename(&path, dst) {
                    let _ = std::fs::remove_file(&path);
                    return Err(err);
                }
                Ok(())
            }
            Self::TempFile(tmp) => tmp.persist(dst).map(|_| ()).map_err(|e| e.error),
        }
    }

    fn discard(self) {
        if let Self::HardLink(path) = self {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Stage `new_bin` to a sibling temp file in `current_bin`'s directory first, then archive
/// `current_bin` -> `<current_bin>.prev`, and atomically rename the staged binary into
/// `current_bin` so staging or install failures never clobber `.prev` and Unix never sees
/// a missing-binary crash window.
pub fn atomic_swap_binary(current_bin: &Path, new_bin: &Path) -> Result<PathBuf, String> {
    let new_meta = std::fs::symlink_metadata(new_bin).map_err(|e| {
        format!(
            "new binary {} does not exist or cannot be inspected: {e}",
            new_bin.display()
        )
    })?;
    if crate::platform::is_reparse_or_symlink(&new_meta) || !new_meta.is_file() {
        return Err(format!(
            "new binary {} does not exist or is not a regular file",
            new_bin.display()
        ));
    }
    if let Ok(cur_meta) = std::fs::symlink_metadata(current_bin) {
        if cur_meta.is_dir() {
            return Err(format!(
                "target binary path {} is a directory",
                current_bin.display()
            ));
        }
    }
    let parent = parent_dir_or_dot(current_bin);
    let prev_bin = prev_binary_path(current_bin);

    // Step 1: Stage `new_bin` into a private O_EXCL sibling temp file BEFORE touching
    // `current_bin` or `<current_bin>.prev`, so ENOSPC or read errors never clobber backup.
    let staged = stage_copy_in_dir(new_bin, parent, "bin-stage")
        .map_err(|e| format!("failed to stage new binary: {e}"))?;

    // Step 2 & 3: Install `staged` -> `current_bin` and publish `<current_bin>.prev`
    // only once install succeeds so install errors never clobber a known-good `.prev`.
    #[cfg(not(windows))]
    {
        let prev_stage = if current_bin.exists() {
            Some(
                PrevStage::stage(current_bin, parent)
                    .map_err(|e| format!("failed to archive previous binary: {e}"))?,
            )
        } else {
            None
        };
        if let Err(e) = staged.persist(current_bin) {
            if let Some(ps) = prev_stage {
                ps.discard();
            }
            return Err(format!("failed to install new binary: {}", e.error));
        }
        if let Some(ps) = prev_stage {
            if let Err(e) = ps.commit(&prev_bin) {
                return Err(format!("failed to publish previous binary backup: {e}"));
            }
        }
        sync_parent_dir(current_bin);
    }

    #[cfg(windows)]
    {
        let staged_path = staged.into_temp_path();
        let mut old_prev_aside: Option<PathBuf> = None;
        let mut moved_current_to_prev = false;
        if current_bin.exists() {
            // On Windows, a running executable cannot be unlinked (`remove_file` fails with
            // access denied), so rename any existing `.prev` aside, then rename `current_bin`
            // to `.prev` before installing `staged`.
            if prev_bin.exists() {
                let aside = unique_sibling_temp_path(current_bin, "oldprev");
                std::fs::rename(&prev_bin, &aside)
                    .map_err(|e| format!("failed to preserve prior backup binary: {e}"))?;
                old_prev_aside = Some(aside);
            }
            if let Err(e) = std::fs::rename(current_bin, &prev_bin) {
                if let Some(ref aside) = old_prev_aside {
                    let _ = std::fs::rename(aside, &prev_bin);
                }
                return Err(format!("failed to archive previous binary: {e}"));
            }
            moved_current_to_prev = true;
        }
        if let Err(e) = staged_path.persist(current_bin) {
            if moved_current_to_prev {
                let _ = std::fs::rename(&prev_bin, current_bin);
            }
            if let Some(ref aside) = old_prev_aside {
                let _ = std::fs::rename(aside, &prev_bin);
            }
            return Err(format!("failed to install new binary: {}", e.error));
        }
        if let Some(aside) = old_prev_aside {
            let _ = std::fs::remove_file(aside);
        }
    }

    Ok(prev_bin)
}

/// Roll back `current_bin` from `<current_bin>.prev` if the 15-second post-restart health sentinel fails.
pub fn rollback_binary(current_bin: &Path) -> Result<(), String> {
    let prev_bin = prev_binary_path(current_bin);
    let prev_meta = std::fs::symlink_metadata(&prev_bin).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            format!("rollback binary {} not found", prev_bin.display())
        } else {
            format!("cannot inspect rollback binary {}: {err}", prev_bin.display())
        }
    })?;
    if crate::platform::is_reparse_or_symlink(&prev_meta) || !prev_meta.is_file() {
        return Err(format!(
            "rollback binary {} is not a regular file",
            prev_bin.display()
        ));
    }

    #[cfg(not(windows))]
    {
        match std::fs::rename(&prev_bin, current_bin) {
            Ok(()) => {
                sync_parent_dir(current_bin);
                Ok(())
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                let parent = parent_dir_or_dot(current_bin);
                let staged = stage_copy_in_dir(&prev_bin, parent, "bin-rollback")
                    .map_err(|err| format!("failed to stage rollback binary: {err}"))?;
                staged
                    .persist(current_bin)
                    .map_err(|err| format!("failed to restore previous binary: {}", err.error))?;
                let _ = std::fs::remove_file(&prev_bin);
                sync_parent_dir(current_bin);
                Ok(())
            }
            Err(e) => Err(format!("failed to restore previous binary: {e}")),
        }
    }

    #[cfg(windows)]
    {
        let mut failed_aside: Option<PathBuf> = None;
        if current_bin.exists() {
            let aside = unique_sibling_temp_path(current_bin, "failed");
            std::fs::rename(current_bin, &aside)
                .map_err(|e| format!("failed to move current binary aside during rollback: {e}"))?;
            failed_aside = Some(aside);
        }
        if let Err(e) = std::fs::rename(&prev_bin, current_bin) {
            if let Some(ref aside) = failed_aside {
                let _ = std::fs::rename(aside, current_bin);
            }
            return Err(format!("failed to restore previous binary: {e}"));
        }
        if let Some(aside) = failed_aside {
            let _ = std::fs::remove_file(aside);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CanaryVerifyReport {
    pub forge: ForgeVerifyReport,
    pub feature_contract_digest: String,
    pub input_axes: usize,
    pub output_axes: usize,
    pub appraisal_eval_ok: bool,
    pub model_numerical_digest: String,
    pub bootstrap_phase: crate::neural::bootstrap::BootstrapPhase,
    pub ephemeral_mcp_port: u16,
    pub require_awake: bool,
}

fn verify_numerical_appraisal_continuity(
    shadow_db_path: &Path,
) -> Result<(String, usize, usize, String), String> {
    use crate::persona_model::{
        Appraisal, FeatureContract, FeatureValue, ModelPackage, Parameter, Tensor,
    };
    use rusqlite::OptionalExtension as _;

    let contract = FeatureContract::standard();
    contract.validate()?;
    let inputs = contract.inputs.len();
    let outputs = contract.outputs.len();
    if inputs != 18 || outputs != 12 {
        return Err(format!(
            "expected 18->12 FeatureContract, got {inputs}->{outputs}"
        ));
    }
    let contract_digest = contract.digest()?;
    let model = ModelPackage {
        version: 1,
        persona: "canary-sentinel".to_owned(),
        contract: contract_digest.clone(),
        predecessor: None,
        hidden_units: 1,
        parameters: vec![Parameter {
            tensor: Tensor::Direct,
            row: 0,
            column: 0,
            value: 0.5,
        }],
        intent: "deterministic canary appraisal continuity check".to_owned(),
        evidence: vec![],
    };
    let mut features = BTreeMap::new();
    if let Some(first_axis) = contract.inputs.first() {
        features.insert(
            first_axis.id.clone(),
            FeatureValue {
                value: Some(0.5),
                evidence: vec!["canary:check:1".to_owned()],
                interpretation: "deterministic canary input".to_owned(),
            },
        );
    }
    let appraisal = Appraisal {
        features,
        reconsideration: None,
    };
    let eval = model.evaluate(&contract, &appraisal)?;
    if eval.outputs.len() != outputs {
        return Err("canary evaluation output dimension mismatch".to_owned());
    }
    for (axis_id, out) in &eval.outputs {
        if !out.value.is_finite()
            || !out.bias.is_finite()
            || !out.direct.is_finite()
            || !out.interaction.is_finite()
        {
            return Err(format!(
                "canary sentinel produced non-finite output on axis '{axis_id}'"
            ));
        }
    }
    let numerical_digest = model.numerical_digest(&contract)?;

    // Inspect the shadow DB: enforce referential integrity and verify every active
    // persona's ModelPackage digest, numerical_digest, and finite 12-axis forward pass.
    let db = open_readonly_sqlite(shadow_db_path)?;
    {
        let mut fk_stmt = db
            .prepare("PRAGMA foreign_key_check")
            .map_err(|e| format!("PRAGMA foreign_key_check prepare failed: {e}"))?;
        let violations: Vec<(String, i64, String, i64)> = fk_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                ))
            })
            .map_err(|e| format!("PRAGMA foreign_key_check query failed: {e}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("PRAGMA foreign_key_check row failed: {e}"))?;
        if !violations.is_empty() {
            let preview: Vec<String> = violations
                .iter()
                .take(5)
                .map(|(tbl, rowid, parent, fkid)| {
                    format!("{tbl}[rowid={rowid}] -> {parent} (fkid={fkid})")
                })
                .collect();
            return Err(format!(
                "shadow db PRAGMA foreign_key_check failed ({} violation(s)): {}",
                violations.len(),
                preview.join(", ")
            ));
        }
    }

    let persona_rows: Vec<(String, Vec<u8>)> = {
        let mut stmt = db
            .prepare(
                "SELECT h.id, o.bytes
                 FROM heads h
                 JOIN objects o ON o.digest = h.digest
                 WHERE h.kind = 'persona'
                 ORDER BY h.id ASC",
            )
            .map_err(|e| format!("failed to query persona heads in shadow db: {e}"))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))
            .map_err(|e| format!("failed to iterate persona heads in shadow db: {e}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("failed to read persona head row in shadow db: {e}"))?;
        rows
    };

    for (persona_id, persona_bytes) in persona_rows {
        let body: serde_json::Value = serde_json::from_slice(&persona_bytes).map_err(|e| {
            format!("canary continuity failed: corrupt persona head '{persona_id}': {e}")
        })?;
        if body.get("lifecycle").and_then(serde_json::Value::as_str) == Some("retired") {
            continue;
        }
        let Some(raw_model) = body
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let model_digest = raw_model.strip_prefix("object:").unwrap_or(raw_model);
        let pkg_bytes: Vec<u8> = db
            .query_row(
                "SELECT bytes FROM objects WHERE digest = ?1",
                rusqlite::params![model_digest],
                |r| r.get(0),
            )
            .map_err(|e| {
                format!(
                    "canary continuity failed: active persona '{persona_id}' references missing object:{model_digest}: {e}"
                )
            })?;
        let pkg: ModelPackage = serde_json::from_slice(&pkg_bytes).map_err(|e| {
            format!(
                "canary continuity failed: active persona '{persona_id}' model object:{model_digest} failed to parse: {e}"
            )
        })?;
        pkg.validate(&contract).map_err(|e| {
            format!(
                "canary continuity failed: active persona '{persona_id}' model failed FeatureContract validation: {e}"
            )
        })?;
        if pkg.persona != persona_id {
            return Err(format!(
                "canary continuity failed: active persona '{persona_id}' model belongs to '{}'",
                pkg.persona
            ));
        }
        let computed_wrapper_digest = pkg.digest().map_err(|e| {
            format!(
                "canary continuity failed: active persona '{persona_id}' model digest computation failed: {e}"
            )
        })?;
        if computed_wrapper_digest != model_digest {
            return Err(format!(
                "canary continuity failed: active persona '{persona_id}' model digest mismatch (stored={model_digest}, computed={computed_wrapper_digest})"
            ));
        }
        let computed_num_digest = pkg.numerical_digest(&contract).map_err(|e| {
            format!(
                "canary continuity failed: active persona '{persona_id}' numerical_digest failed: {e}"
            )
        })?;
        if let Some(stored_num) = body
            .get("numerical_digest")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            if stored_num != computed_num_digest {
                return Err(format!(
                    "canary continuity failed: active persona '{persona_id}' numerical_digest mismatch (stored={stored_num}, computed={computed_num_digest})"
                ));
            }
        }
        if let Some(epoch) = body
            .get("epoch")
            .and_then(serde_json::Value::as_u64)
            .filter(|&e| e > 0)
        {
            let adoption_id = super::adoption::id_for(&persona_id, epoch);
            let adoption_bytes: Option<Vec<u8>> = db
                .query_row(
                    "SELECT o.bytes FROM heads h JOIN objects o ON o.digest = h.digest
                     WHERE h.kind = 'adoption' AND h.id = ?1",
                    rusqlite::params![adoption_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| {
                    format!(
                        "canary continuity failed: adoption lookup for '{persona_id}' epoch {epoch} failed: {e}"
                    )
                })?;
            if let Some(ab) = adoption_bytes {
                let adoption: super::adoption::AdoptionRecord =
                    serde_json::from_slice(&ab).map_err(|e| {
                        format!(
                            "canary continuity failed: corrupt adoption record for '{persona_id}' epoch {epoch}: {e}"
                        )
                    })?;
                if adoption.wrapper_digest != model_digest {
                    return Err(format!(
                        "canary continuity failed: active persona '{persona_id}' epoch {epoch} wrapper digest mismatch (adoption={}, persona={model_digest})",
                        adoption.wrapper_digest
                    ));
                }
                if adoption.numerical_digest != computed_num_digest {
                    return Err(format!(
                        "canary continuity failed: active persona '{persona_id}' epoch {epoch} numerical_digest mismatch (adoption={}, computed={computed_num_digest})",
                        adoption.numerical_digest
                    ));
                }
            }
        }
        let persona_eval = pkg.evaluate(&contract, &appraisal).map_err(|e| {
            format!(
                "canary continuity failed: active persona '{persona_id}' forward pass failed: {e}"
            )
        })?;
        if persona_eval.outputs.len() != outputs {
            return Err(format!(
                "canary continuity failed: active persona '{persona_id}' produced {} outputs (expected {outputs})",
                persona_eval.outputs.len()
            ));
        }
        for (axis_id, out) in &persona_eval.outputs {
            if !out.value.is_finite()
                || !out.bias.is_finite()
                || !out.direct.is_finite()
                || !out.interaction.is_finite()
            {
                return Err(format!(
                    "canary continuity failed: active persona '{persona_id}' produced non-finite output on axis '{axis_id}'"
                ));
            }
        }
    }

    Ok((contract_digest, inputs, outputs, numerical_digest))
}

/// Full self-recursive canary verification (`ai-personas canary-verify --sqlite <path> [--require-awake]`):
/// 1. Online WAL snapshot via `rusqlite::backup::Backup` + `PRAGMA quick_check`.
/// 2. `neural-runtime-v3` + `DecisionV5` schema + 18-to-12 `FeatureContract` numerical appraisal continuity.
/// 3. Ephemeral 5-phase `PersonaBootstrapFsm` boot on port `0` confirming `PersonaAwake`.
pub async fn canary_verify_shadow_db_async(
    sqlite_path: &Path,
    require_awake: bool,
) -> Result<CanaryVerifyReport, String> {
    let temp_dir = tempfile::Builder::new()
        .prefix("ai-personas-canary-")
        .tempdir()
        .map_err(|e| format!("failed to create private canary temp dir: {e}"))?;
    let shadow_dir = temp_dir.path().to_path_buf();
    let shadow_db = shadow_dir.join("neural.sqlite");
    let isolated_fabric_db = shadow_dir.join("fabric.sqlite");

    snapshot_wal_database(sqlite_path, &shadow_db)?;
    let forge = forge_verify_shadow_db(&shadow_db)?;
    let (feature_contract_digest, input_axes, output_axes, model_numerical_digest) =
        verify_numerical_appraisal_continuity(&shadow_db)?;

    let mut cfg = crate::neural::bootstrap::AtomicBootstrapConfig::for_workspace(&shadow_dir, 0);
    cfg.probe_timeout_ms = 150;
    cfg.probe_workcells = false;
    cfg.isolated_fabric_db = Some(isolated_fabric_db);
    let runtime = crate::neural::bootstrap::PersonaBootstrapFsm::new(cfg).run().await?;
    let phase = runtime.report.phase;
    let port = runtime.gateway.port();
    runtime.gateway.shutdown();

    if require_awake && phase != crate::neural::bootstrap::BootstrapPhase::PersonaAwake {
        return Err(format!("canary bootstrap did not reach PersonaAwake: {phase:?}"));
    }

    Ok(CanaryVerifyReport {
        forge,
        feature_contract_digest,
        input_axes,
        output_axes,
        appraisal_eval_ok: true,
        model_numerical_digest,
        bootstrap_phase: phase,
        ephemeral_mcp_port: port,
        require_awake,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona_model::{FeatureContract, ModelPackage, Parameter, Tensor};

    #[test]
    fn atomic_swap_binary_replaces_in_place_preserves_prev_and_rolls_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let current = dir.path().join("personas-desktop");
        let staged_new = dir.path().join("personas-desktop.candidate");
        std::fs::write(&current, b"binary-v1").expect("write v1");
        std::fs::write(&staged_new, b"binary-v2").expect("write v2");

        let prev = atomic_swap_binary(&current, &staged_new).expect("atomic swap");
        assert_eq!(std::fs::read(&current).expect("read current"), b"binary-v2");
        assert_eq!(std::fs::read(&prev).expect("read prev"), b"binary-v1");

        // Ensure no leftover staging temp files remain in directory.
        let leftover: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");

        rollback_binary(&current).expect("rollback");
        assert_eq!(
            std::fs::read(&current).expect("read rolled back"),
            b"binary-v1"
        );
    }

    #[test]
    fn verify_numerical_appraisal_continuity_validates_active_personas_and_fks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let contract = FeatureContract::standard();
        let contract_digest = contract.digest().expect("contract digest");
        let pkg = ModelPackage {
            version: 1,
            persona: "maya".to_owned(),
            contract: contract_digest,
            predecessor: None,
            hidden_units: 1,
            parameters: vec![Parameter {
                tensor: Tensor::Direct,
                row: 0,
                column: 0,
                value: 0.4,
            }],
            intent: "canary active persona model".to_owned(),
            evidence: vec![],
        };
        let model_digest = pkg.digest().expect("pkg digest");
        let num_digest = pkg.numerical_digest(&contract).expect("num digest");

        let store = crate::neural::store::Store::create(dir.path(), |tx| {
            let stored_digest = crate::neural::store::put(tx, &pkg)?;
            assert_eq!(stored_digest, model_digest);
            let persona_body = serde_json::json!({
                "id": "maya",
                "label": "Maya",
                "seed": "careful engineer",
                "seed_author": "operator",
                "model": model_digest,
                "numerical_digest": num_digest,
                "epoch": 1,
                "lifecycle": "active"
            });
            crate::neural::store::write(tx, "persona", "maya", 0, &persona_body, None)?;
            Ok(())
        })
        .expect("create store");
        drop(store);

        let db_path = dir.path().join("neural.sqlite");
        let (_, in_axes, out_axes, _) =
            verify_numerical_appraisal_continuity(&db_path).expect("valid shadow db passes");
        assert_eq!((in_axes, out_axes), (18, 12));

        // Corrupt the stored numerical_digest on the persona head -> must fail continuity.
        let conn = Connection::open(&db_path).expect("open db");
        let bad_body = serde_json::json!({
            "id": "maya",
            "label": "Maya",
            "seed": "careful engineer",
            "seed_author": "operator",
            "model": model_digest,
            "numerical_digest": "0000000000000000000000000000000000000000000000000000000000000000",
            "epoch": 1,
            "lifecycle": "active"
        });
        let bad_bytes = serde_json::to_vec(&bad_body).expect("serialize bad body");
        conn.execute(
            "INSERT OR IGNORE INTO objects(digest, media, bytes) VALUES('bad_head_digest', 'application/json', ?1)",
            rusqlite::params![bad_bytes],
        )
        .expect("insert bad head obj");
        conn.execute(
            "UPDATE heads SET digest = 'bad_head_digest' WHERE kind = 'persona' AND id = 'maya'",
            [],
        )
        .expect("update head");
        drop(conn);

        let err = verify_numerical_appraisal_continuity(&db_path)
            .expect_err("mismatched numerical_digest must fail canary continuity");
        assert!(
            err.contains("numerical_digest mismatch"),
            "unexpected error: {err}"
        );

        // Introduce a foreign-key violation -> PRAGMA foreign_key_check must reject shadow db.
        let conn = Connection::open(&db_path).expect("reopen db");
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO events(work, actor, target, kind, digest, invocation, created)
             VALUES('w1', 'maya', 'maya', 'note', 'nonexistent_object_digest', NULL, 1);",
        )
        .expect("insert dangling event");
        drop(conn);

        let fk_err = verify_numerical_appraisal_continuity(&db_path)
            .expect_err("foreign key violation must fail canary continuity");
        assert!(
            fk_err.contains("PRAGMA foreign_key_check failed"),
            "unexpected fk error: {fk_err}"
        );
    }

    #[test]
    fn constitutional_firewall_blocks_normalization_bypasses_and_protected_paths() {
        let blocked = [
            "./src/neural/evolution.rs",
            "src/neural/../neural/evolution.rs",
            "src//neural//evolution.rs",
            r"src\neural\evolution.rs",
            "SRC/NEURAL/EVOLUTION.RS",
            "CARGO.TOML",
            "./Cargo.lock",
            "src/persona_model/paths.rs",
            "src/persona_model",
            r".\src\persona_model\paths.rs",
            "src/neural/vault.rs",
            "./src/neural/homeostasis.rs",
            "SRC/NEURAL/CONNECTION.RS",
            ".cargo/config.toml",
            r".\.CARGO\config.toml",
            "src/neural/platform_key.rs",
            "src/neural/bootstrap.rs",
            "src/neural/mod.rs",
            "src/neural/commands/local.rs",
            "../outside.rs",
            "src/foo/../bar.rs",
            "/etc/passwd",
            "\"src/neural/evolution.rs\"",
            "",
        ];
        for path in blocked {
            assert!(
                assert_patch_respects_constitutional_firewall(&[path.to_owned()]).is_err(),
                "constitutional firewall must block '{path}'"
            );
        }

        let allowed = [
            "src/neural/tray.rs".to_owned(),
            "./src/neural/footprint.rs".to_owned(),
            "docs/notes.md".to_owned(),
        ];
        assert!(assert_patch_respects_constitutional_firewall(&allowed).is_ok());
    }
}
