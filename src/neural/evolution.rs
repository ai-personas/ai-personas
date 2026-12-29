//! Two-Layer Self-Recursive Evolution Forge (`src/neural/evolution.rs`).
//!
//! - Out-of-tree `git worktree` isolation with scrubbed git environment and `Drop` cleanup guard.
//! - Online consistent WAL database snapshotting via `rusqlite::backup::Backup` + `PRAGMA quick_check`
//!   (never raw `fs::copy` on active WAL databases).
//! - Compile & library test gate (`RUSTFLAGS="-D warnings" cargo check --locked --release --bins`
//!   and `cargo test --locked --lib`, plus `--features desktop` checks when enabled).
//! - Deterministic `forge-verify --shadow-db <path>` and `canary-verify --sqlite <path>` gates.
//! - Circuit breakers (max 1 failed retry per fingerprint / 24h, max 3 PRs/day) and atomic
//!   `personas-desktop` -> `personas-desktop.prev` swap with rollback helper.

use super::protocol;
use rusqlite::{backup::Backup, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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
    // Self-evolution, homeostasis, bootstrap, and security/secret hygiene core
    "src/neural/evolution.rs",
    "src/secret_hygiene.rs",
    "src/auth.rs",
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
    "src/protocol/mcp.rs",
    "src/persona_model.rs",
    "src/persona_model/",
    "src/host_command.rs",
    "src/platform.rs",
    "src/process_control.rs",
    // Level-1 persona maturity, character, assessment, adoption, and read-scope isolation
    "src/neural/assessment.rs",
    "src/neural/assessment/",
    "src/neural/character.rs",
    "src/neural/character_paths.rs",
    "src/neural/adoption.rs",
    "src/neural/development.rs",
    "src/neural/context/read_scope.rs",
    "src/neural/revision_uses/",
    // Fabric, runtime execution, protocol, storage, and browser bridge security core
    "src/fabric.rs",
    "src/neural/runner.rs",
    "src/neural/runner/",
    "src/neural/operations.rs",
    "src/neural/operations/",
    "src/neural/store.rs",
    "src/store.rs",
    "src/neural/protocol.rs",
    "src/neural/web_handoff.rs",
    "extensions/gemini-acp-bridge/",
    "scripts/browser_acp_bridge.py",
    // CLI, library, binary, and canary entrypoints
    "src/main.rs",
    "src/lib.rs",
    "src/bin/",
    // Build, dependency, toolchain, and CI configuration
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
    "rust-toolchain",
    "rust-toolchain.toml",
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

/// Inspect NUL-delimited `git diff --raw -z` output, rejecting symlinks (`120000`),
/// gitlinks/submodules (`160000`), malformed records, and any modified/added/deleted
/// or rename/copy endpoint (`R*`/`C*`) matching the constitutional firewall.
pub fn assert_git_diff_raw_z_respects_constitutional_firewall(
    raw_diff_z: &[u8],
) -> Result<Vec<String>, String> {
    if raw_diff_z.is_empty() {
        return Ok(Vec::new());
    }
    if !raw_diff_z.ends_with(&[0]) {
        return Err(
            "constitutional firewall rejects malformed git diff --raw -z output: missing trailing NUL"
                .to_owned(),
        );
    }

    let mut fields = raw_diff_z[..raw_diff_z.len() - 1].split(|&b| b == 0);
    let mut changed_paths = Vec::new();
    while let Some(header_bytes) = fields.next() {
        let header = std::str::from_utf8(header_bytes).map_err(|e| {
            format!("constitutional firewall blocks non-UTF-8 git diff header: {e}")
        })?;
        let rest = header.strip_prefix(':').ok_or_else(|| {
            format!(
                "constitutional firewall rejects malformed git diff --raw -z header: {header:?}"
            )
        })?;
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(format!(
                "constitutional firewall rejects malformed git diff --raw -z header (expected 5 fields): {header:?}"
            ));
        }
        let src_mode = parts[0];
        let dst_mode = parts[1];
        let status = parts[4];
        let Some(&status_code) = status.as_bytes().first() else {
            return Err(format!(
                "constitutional firewall rejects git diff --raw -z record with empty status: {header:?}"
            ));
        };

        let path1_bytes = fields.next().ok_or_else(|| {
            format!(
                "constitutional firewall rejects truncated git diff --raw -z record after header {header:?}"
            )
        })?;
        let path1 = std::str::from_utf8(path1_bytes).map_err(|e| {
            format!("constitutional firewall blocks non-UTF-8 path in git diff: {e}")
        })?;

        let mut record_paths = vec![path1.to_owned()];
        if matches!(status_code, b'R' | b'C') {
            let path2_bytes = fields.next().ok_or_else(|| {
                format!(
                    "constitutional firewall rejects truncated git diff --raw -z rename/copy record after '{path1}'"
                )
            })?;
            let path2 = std::str::from_utf8(path2_bytes).map_err(|e| {
                format!("constitutional firewall blocks non-UTF-8 destination path in git diff: {e}")
            })?;
            record_paths.push(path2.to_owned());
        }

        if src_mode == "120000" || dst_mode == "120000" {
            return Err(format!(
                "constitutional firewall blocks symlink change (mode {src_mode}->{dst_mode}) at '{}'",
                record_paths.join(" -> ")
            ));
        }
        if src_mode == "160000" || dst_mode == "160000" {
            return Err(format!(
                "constitutional firewall blocks gitlink/submodule change (mode {src_mode}->{dst_mode}) at '{}'",
                record_paths.join(" -> ")
            ));
        }

        assert_patch_respects_constitutional_firewall(&record_paths)?;
        changed_paths.extend(record_paths);
    }

    Ok(changed_paths)
}

fn scrubbed_git_command(dir: &Path) -> Command {
    let clean_env = crate::host_command::command_environment();
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).env_clear().envs(
        clean_env.into_iter().filter(|(k, _)| {
            !k.to_string_lossy()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("git_"))
        }),
    );
    cmd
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
        let status = scrubbed_git_command(repo_root)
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

    /// Inspect `git diff --raw -z` against `base_ref` inside this worktree, rejecting
    /// symlinks (`120000`), submodules (`160000`), and any path (including both rename
    /// endpoints) covered by `PROTECTED_CONSTITUTIONAL_PREFIXES`.
    pub fn assert_diff_respects_constitutional_firewall(
        &self,
        base_ref: &str,
    ) -> Result<Vec<String>, String> {
        if base_ref.is_empty()
            || base_ref.starts_with('-')
            || base_ref.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(format!(
                "invalid git base_ref for constitutional firewall diff: {base_ref:?}"
            ));
        }
        let output = scrubbed_git_command(&self.worktree_path)
            .args([
                "diff",
                "--raw",
                "-z",
                "--no-ext-diff",
                "--no-textconv",
                "-M",
                base_ref,
                "--",
            ])
            .output()
            .map_err(|e| format!("failed to run git diff --raw -z in evolution worktree: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "git diff --raw -z failed with status {}: {}",
                output.status,
                stderr.trim()
            ));
        }
        assert_git_diff_raw_z_respects_constitutional_firewall(&output.stdout)
    }
}

impl Drop for EvolutionWorktree {
    fn drop(&mut self) {
        let _ = scrubbed_git_command(&self.repo_root)
            .args(["worktree", "remove", "--force", "--"])
            .arg(&self.worktree_path)
            .status();
        let _ = scrubbed_git_command(&self.repo_root)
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

fn ci_compile_gate_commands() -> &'static [&'static [&'static str]] {
    #[cfg(feature = "desktop")]
    {
        &[
            &[
                "check",
                "--locked",
                "--release",
                "--features",
                "desktop",
                "--bins",
            ],
            &["check", "--locked", "--release", "--bins"],
            &["test", "--locked", "--lib", "--features", "desktop"],
        ]
    }
    #[cfg(not(feature = "desktop"))]
    {
        &[
            &["check", "--locked", "--release", "--bins"],
            &["test", "--locked", "--lib"],
        ]
    }
}

/// Run release binary compile checks and library unit tests inside an isolated evolution
/// worktree with `RUSTFLAGS="-D warnings"` and host secrets scrubbed from the environment.
pub fn run_ci_compile_gate(worktree_dir: &Path) -> Result<(), String> {
    let gates = ci_compile_gate_commands();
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
    tmp.as_file().set_permissions(perms)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

#[cfg(not(windows))]
struct HardLinkGuard(Option<PathBuf>);

#[cfg(not(windows))]
impl Drop for HardLinkGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(not(windows))]
enum PrevStage {
    HardLink(HardLinkGuard),
    TempFile(tempfile::NamedTempFile),
}

#[cfg(not(windows))]
impl PrevStage {
    fn stage(current_bin: &Path, parent: &Path) -> std::io::Result<Self> {
        let link_path = unique_sibling_temp_path(current_bin, "prev");
        if std::fs::hard_link(current_bin, &link_path).is_ok() {
            Ok(Self::HardLink(HardLinkGuard(Some(link_path))))
        } else {
            Ok(Self::TempFile(stage_copy_in_dir(
                current_bin,
                parent,
                "bin-prev",
            )?))
        }
    }

    /// Publish staged backup to `dst`. If publishing fails after `current_bin` was already
    /// replaced, restore `current_bin` from the staged backup before returning the error
    /// so we never leave `current_bin` swapped with a destroyed backup.
    fn commit_or_restore(self, dst: &Path, current_bin: &Path) -> Result<(), String> {
        match self {
            Self::HardLink(mut guard) => {
                let Some(path) = guard.0.take() else {
                    return Err("previous binary hardlink stage was already consumed".to_owned());
                };
                match std::fs::rename(&path, dst) {
                    Ok(()) => Ok(()),
                    Err(commit_err) => match std::fs::rename(&path, current_bin) {
                        Ok(()) => {
                            sync_parent_dir(current_bin);
                            Err(format!(
                                "failed to publish previous binary backup (restored {}): {commit_err}",
                                current_bin.display()
                            ))
                        }
                        Err(restore_err) => {
                            guard.0 = Some(path);
                            Err(format!(
                                "failed to publish previous binary backup ({commit_err}) and failed to restore {} ({restore_err})",
                                current_bin.display()
                            ))
                        }
                    },
                }
            }
            Self::TempFile(tmp) => match tmp.persist(dst) {
                Ok(_) => Ok(()),
                Err(persist_err) => {
                    let commit_err = persist_err.error;
                    match persist_err.file.persist(current_bin) {
                        Ok(_) => {
                            sync_parent_dir(current_bin);
                            Err(format!(
                                "failed to publish previous binary backup (restored {}): {commit_err}",
                                current_bin.display()
                            ))
                        }
                        Err(restore_err) => Err(format!(
                            "failed to publish previous binary backup ({commit_err}) and failed to restore {} ({})",
                            current_bin.display(),
                            restore_err.error
                        )),
                    }
                }
            },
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if new_meta.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "new binary {} is not executable (mode {:o})",
                new_bin.display(),
                new_meta.permissions().mode() & 0o7777
            ));
        }
    }
    let current_exists = match std::fs::symlink_metadata(current_bin) {
        Ok(cur_meta) => {
            if crate::platform::is_reparse_or_symlink(&cur_meta) {
                return Err(format!(
                    "target binary path {} is a symlink or reparse point",
                    current_bin.display()
                ));
            }
            if cur_meta.is_dir() {
                return Err(format!(
                    "target binary path {} is a directory",
                    current_bin.display()
                ));
            }
            if !cur_meta.is_file() {
                return Err(format!(
                    "target binary path {} is not a regular file",
                    current_bin.display()
                ));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(format!(
                "cannot inspect target binary {}: {err}",
                current_bin.display()
            ));
        }
    };
    let parent = parent_dir_or_dot(current_bin);
    let prev_bin = prev_binary_path(current_bin);

    // Step 1: Stage `new_bin` into a private O_EXCL sibling temp file BEFORE touching
    // `current_bin` or `<current_bin>.prev`, so ENOSPC or read errors never clobber backup.
    let staged = stage_copy_in_dir(new_bin, parent, "bin-stage")
        .map_err(|e| format!("failed to stage new binary: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let staged_mode = staged
            .as_file()
            .metadata()
            .map_err(|e| format!("failed to inspect staged binary permissions: {e}"))?
            .permissions()
            .mode();
        if staged_mode & 0o111 == 0 {
            return Err(format!(
                "staged binary for {} lost executable permissions (mode {:o})",
                new_bin.display(),
                staged_mode & 0o7777
            ));
        }
    }

    // Step 2 & 3: Install `staged` -> `current_bin` and publish `<current_bin>.prev`
    // only once install succeeds; if publishing `.prev` fails, restore `current_bin`.
    #[cfg(not(windows))]
    {
        let prev_stage = if current_exists {
            Some(
                PrevStage::stage(current_bin, parent)
                    .map_err(|e| format!("failed to archive previous binary: {e}"))?,
            )
        } else {
            None
        };
        if let Err(e) = staged.persist(current_bin) {
            return Err(format!("failed to install new binary: {}", e.error));
        }
        if let Some(ps) = prev_stage {
            ps.commit_or_restore(&prev_bin, current_bin)?;
        }
        sync_parent_dir(current_bin);
    }

    #[cfg(windows)]
    {
        let staged_path = staged.into_temp_path();
        let mut old_prev_aside: Option<PathBuf> = None;
        let mut moved_current_to_prev = false;
        if current_exists {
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
    #[cfg_attr(not(windows), allow(unused_variables))]
    let current_exists = match std::fs::symlink_metadata(current_bin) {
        Ok(cur_meta) => {
            if cur_meta.is_dir() {
                return Err(format!(
                    "target binary path {} is a directory",
                    current_bin.display()
                ));
            }
            if crate::platform::is_reparse_or_symlink(&cur_meta) {
                return Err(format!(
                    "target binary path {} is a symlink or reparse point",
                    current_bin.display()
                ));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(format!(
                "cannot inspect target binary {}: {err}",
                current_bin.display()
            ));
        }
    };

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
        if current_exists {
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
    #[serde(default)]
    pub persona_numerical_digests: BTreeMap<String, String>,
    #[serde(default)]
    pub workspace_numerical_digest: String,
    pub bootstrap_phase: crate::neural::bootstrap::BootstrapPhase,
    pub ephemeral_mcp_port: u16,
    pub require_awake: bool,
}

#[derive(Debug)]
struct ContinuitySummary {
    feature_contract_digest: String,
    input_axes: usize,
    output_axes: usize,
    model_numerical_digest: String,
    persona_numerical_digests: BTreeMap<String, String>,
    workspace_numerical_digest: String,
}

fn compute_workspace_numerical_digest(
    contract_digest: &str,
    persona_digests: &BTreeMap<String, String>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"canary-workspace-numerics-v1\0");
    hasher.update((contract_digest.len() as u64).to_le_bytes());
    hasher.update(contract_digest.as_bytes());
    hasher.update((persona_digests.len() as u64).to_le_bytes());
    for (persona_id, digest) in persona_digests {
        hasher.update((persona_id.len() as u64).to_le_bytes());
        hasher.update(persona_id.as_bytes());
        hasher.update((digest.len() as u64).to_le_bytes());
        hasher.update(digest.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn verify_numerical_appraisal_continuity(
    shadow_db_path: &Path,
) -> Result<ContinuitySummary, String> {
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
    let sentinel_numerical_digest = model.numerical_digest(&contract)?;

    // Inspect the shadow DB: enforce referential integrity and verify every active
    // persona's ModelPackage digest, AdoptionRecord continuity, and finite 12-axis forward pass.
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

    let mut persona_numerical_digests: BTreeMap<String, String> = BTreeMap::new();

    for (persona_id, persona_bytes) in persona_rows {
        let persona: protocol::Persona = serde_json::from_slice(&persona_bytes).map_err(|e| {
            format!("canary continuity failed: corrupt persona head '{persona_id}': {e}")
        })?;
        if persona.id != persona_id {
            return Err(format!(
                "canary continuity failed: persona head '{persona_id}' declares mismatched id '{}'",
                persona.id
            ));
        }
        if persona.lifecycle == "retired" {
            continue;
        }
        let Some(raw_model) = persona
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            if persona.epoch > 0 {
                return Err(format!(
                    "canary continuity failed: active persona '{persona_id}' has epoch {} without an active model",
                    persona.epoch
                ));
            }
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
        if persona.epoch > 0 {
            let epoch = persona.epoch;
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
            let Some(ab) = adoption_bytes else {
                return Err(format!(
                    "canary continuity failed: active persona '{persona_id}' epoch {epoch} is missing required adoption record 'adoption:{adoption_id}'"
                ));
            };
            let adoption: super::adoption::AdoptionRecord =
                serde_json::from_slice(&ab).map_err(|e| {
                    format!(
                        "canary continuity failed: corrupt adoption record for '{persona_id}' epoch {epoch}: {e}"
                    )
                })?;
            if adoption.owner != persona_id || adoption.epoch != epoch {
                return Err(format!(
                    "canary continuity failed: adoption record 'adoption:{adoption_id}' identity mismatch (owner={}, epoch={})",
                    adoption.owner, adoption.epoch
                ));
            }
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
        persona_numerical_digests.insert(persona_id, computed_num_digest);
    }

    let workspace_numerical_digest =
        compute_workspace_numerical_digest(&contract_digest, &persona_numerical_digests);
    let model_numerical_digest = if persona_numerical_digests.is_empty() {
        sentinel_numerical_digest
    } else {
        workspace_numerical_digest.clone()
    };

    Ok(ContinuitySummary {
        feature_contract_digest: contract_digest,
        input_axes: inputs,
        output_axes: outputs,
        model_numerical_digest,
        persona_numerical_digests,
        workspace_numerical_digest,
    })
}

fn check_canary_require_awake(
    phase: crate::neural::bootstrap::BootstrapPhase,
    sustaining_brain: &crate::neural::bootstrap::SustainingBrainSource,
) -> Result<(), String> {
    if phase != crate::neural::bootstrap::BootstrapPhase::PersonaAwake {
        return Err(format!(
            "canary bootstrap did not reach PersonaAwake: {phase:?}"
        ));
    }
    if let crate::neural::bootstrap::SustainingBrainSource::DegradedNoWire { reason } =
        sustaining_brain
    {
        return Err(format!(
            "canary bootstrap reached PersonaAwake in DegradedNoWire state (--require-awake requires a live sustaining brain): {reason}"
        ));
    }
    Ok(())
}

/// Full self-recursive canary verification (`ai-personas canary-verify --sqlite <path> [--require-awake]`):
/// 1. Online WAL snapshot via `rusqlite::backup::Backup` + `PRAGMA quick_check`.
/// 2. `neural-runtime-v3` + `DecisionV5` schema + 18-to-12 `FeatureContract` numerical appraisal continuity.
/// 3. Ephemeral 5-phase `PersonaBootstrapFsm` boot on port `0` confirming `PersonaAwake`
///    (and a live sustaining brain when `require_awake == true`).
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
    let continuity = verify_numerical_appraisal_continuity(&shadow_db)?;

    let mut cfg = crate::neural::bootstrap::AtomicBootstrapConfig::for_workspace(&shadow_dir, 0);
    cfg.probe_timeout_ms = 150;
    cfg.probe_workcells = false;
    cfg.isolated_fabric_db = Some(isolated_fabric_db);
    let runtime = crate::neural::bootstrap::PersonaBootstrapFsm::new(cfg).run().await?;
    let phase = runtime.report.phase;
    let sustaining_brain = runtime.report.sustaining_brain.clone();
    let port = runtime.gateway.port();
    runtime.gateway.shutdown();

    if require_awake {
        check_canary_require_awake(phase, &sustaining_brain)?;
    }

    Ok(CanaryVerifyReport {
        forge,
        feature_contract_digest: continuity.feature_contract_digest,
        input_axes: continuity.input_axes,
        output_axes: continuity.output_axes,
        appraisal_eval_ok: true,
        model_numerical_digest: continuity.model_numerical_digest,
        persona_numerical_digests: continuity.persona_numerical_digests,
        workspace_numerical_digest: continuity.workspace_numerical_digest,
        bootstrap_phase: phase,
        ephemeral_mcp_port: port,
        require_awake,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona_model::{FeatureContract, ModelPackage, Parameter, Tensor};
    use std::collections::BTreeSet;

    fn mark_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).expect("metadata").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).expect("chmod 0755");
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
    }

    fn make_test_persona(
        id: &str,
        model: Option<String>,
        epoch: u64,
        lifecycle: &str,
    ) -> protocol::Persona {
        protocol::Persona {
            id: id.to_owned(),
            label: id.to_owned(),
            seed: "careful engineer".to_owned(),
            seed_author: "operator".to_owned(),
            origin: protocol::PersonaOrigin::FreshSeed,
            model,
            epoch,
            lifecycle: lifecycle.to_owned(),
            provider: crate::provider::DirectSettings {
                mode: crate::provider::AccessMode::LocalLlm,
                model: "test-model".to_owned(),
                effort: "medium".to_owned(),
                max_output_tokens: None,
                endpoint_url: Some("http://127.0.0.1:18080/v1".to_owned()),
                custom_headers: BTreeMap::new(),
                acp_agent: None,
                credentials: crate::provider::CredentialReference::ApiKey {
                    key_env: crate::provider::SecretReference {
                        env: "OPENAI_API_KEY".to_owned(),
                    },
                    account_env: crate::provider::SecretReference {
                        env: "OPENAI_ACCOUNT".to_owned(),
                    },
                },
                evidence: crate::provider::CapabilityEvidence {
                    mode: crate::provider::AccessMode::LocalLlm,
                    model: "test-model".to_owned(),
                    efforts: BTreeSet::new(),
                    account_env: crate::provider::AccountBindingReference::Environment(
                        crate::provider::SecretReference {
                            env: "OPENAI_ACCOUNT".to_owned(),
                        },
                    ),
                    account_sha256: "0".repeat(64),
                    transport_profile: "local_llm".to_owned(),
                    catalog_evidence_sha256: None,
                    structured_output_evidence_sha256: None,
                },
            },
        }
    }

    fn make_test_adoption(
        owner: &str,
        epoch: u64,
        wrapper_digest: &str,
        numerical_digest: &str,
    ) -> super::super::adoption::AdoptionRecord {
        super::super::adoption::AdoptionRecord {
            owner: owner.to_owned(),
            epoch,
            transition: super::super::adoption::AdoptionTransition::InitialActivation,
            status: super::super::adoption::AdoptionStatus::ActiveUnderObservation,
            decision: "experience:event-1@1".to_owned(),
            model_changed_event: "experience:event-1@1".to_owned(),
            work: String::new(),
            identity: format!("persona:{owner}@1"),
            wrapper_digest: wrapper_digest.to_owned(),
            numerical_digest: numerical_digest.to_owned(),
            prior_wrapper_digest: None,
            prior_numerical_digest: None,
            numerical_change: None,
            candidate: None,
            development: None,
            assessment: None,
            reason: "initial canary activation".to_owned(),
            inspected_evidence: Vec::new(),
            follow_up_plan: None,
            restored_from_epoch: None,
            invalidated_contextual_evaluations: Vec::new(),
            status_updated_by: None,
            status_reason: None,
            status_evidence: Vec::new(),
            superseded_by_adoption: None,
            created_unix: 1_700_000_000,
        }
    }

    #[test]
    fn atomic_swap_binary_replaces_in_place_preserves_prev_and_rolls_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let current = dir.path().join("personas-desktop");
        let staged_new = dir.path().join("personas-desktop.candidate");
        std::fs::write(&current, b"binary-v1").expect("write v1");
        std::fs::write(&staged_new, b"binary-v2").expect("write v2");
        mark_executable(&current);
        mark_executable(&staged_new);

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
    fn atomic_swap_and_rollback_reject_unsafe_targets_and_restore_on_prev_commit_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let candidate = dir.path().join("candidate-bin");
        std::fs::write(&candidate, b"binary-v2").expect("write candidate");

        // On Unix, swapping a non-executable candidate must fail fast.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&candidate)
                .expect("metadata")
                .permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&candidate, perms).expect("chmod 0644");
            let current = dir.path().join("target-nonexec");
            std::fs::write(&current, b"binary-v1").expect("write current");
            mark_executable(&current);
            let err = atomic_swap_binary(&current, &candidate)
                .expect_err("non-executable new_bin must be rejected");
            assert!(err.contains("not executable"), "unexpected error: {err}");
        }

        mark_executable(&candidate);

        // Symlink `current_bin` must be rejected by atomic_swap_binary.
        #[cfg(unix)]
        {
            let real_bin = dir.path().join("real-bin");
            std::fs::write(&real_bin, b"binary-v1").expect("write real");
            mark_executable(&real_bin);
            let link_bin = dir.path().join("link-bin");
            std::os::unix::fs::symlink(&real_bin, &link_bin).expect("create symlink");
            let err = atomic_swap_binary(&link_bin, &candidate)
                .expect_err("symlink current_bin must be rejected");
            assert!(err.contains("symlink"), "unexpected error: {err}");
            assert_eq!(std::fs::read(&real_bin).expect("real intact"), b"binary-v1");
        }

        // If publishing `.prev` fails on Unix (e.g., `.prev` is a directory), `current_bin`
        // must be restored to v1 rather than left swapped without a backup.
        #[cfg(not(windows))]
        {
            let current = dir.path().join("restore-bin");
            std::fs::write(&current, b"binary-v1").expect("write v1");
            mark_executable(&current);
            let prev_dir = prev_binary_path(&current);
            std::fs::create_dir(&prev_dir).expect("create blocking prev dir");

            let err = atomic_swap_binary(&current, &candidate)
                .expect_err("blocking .prev directory must fail commit");
            assert!(err.contains("restored"), "unexpected error: {err}");
            assert_eq!(
                std::fs::read(&current).expect("current restored to v1"),
                b"binary-v1"
            );
            let leftover: Vec<_> = std::fs::read_dir(dir.path())
                .expect("read_dir")
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
        }

        // `rollback_binary` must reject a directory `current_bin`.
        let target_dir = dir.path().join("rollback-dir-target");
        std::fs::create_dir(&target_dir).expect("create target dir");
        let prev_for_dir = prev_binary_path(&target_dir);
        std::fs::write(&prev_for_dir, b"binary-v1").expect("write prev");
        mark_executable(&prev_for_dir);
        let rb_err =
            rollback_binary(&target_dir).expect_err("rollback into directory must be rejected");
        assert!(rb_err.contains("directory"), "unexpected error: {rb_err}");
        assert!(prev_for_dir.is_file(), ".prev must remain intact");
    }

    #[test]
    fn verify_numerical_appraisal_continuity_validates_real_personas_adoptions_and_fks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let contract = FeatureContract::standard();
        let contract_digest = contract.digest().expect("contract digest");
        let pkg = ModelPackage {
            version: 1,
            persona: "maya".to_owned(),
            contract: contract_digest.clone(),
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
            let persona = make_test_persona("maya", Some(model_digest.clone()), 1, "active");
            crate::neural::store::write(tx, "persona", "maya", 0, &persona, None)?;
            let adoption = make_test_adoption("maya", 1, &model_digest, &num_digest);
            super::super::adoption::record_switch(tx, "", &adoption)?;
            Ok(())
        })
        .expect("create store");
        drop(store);

        let db_path = dir.path().join("neural.sqlite");
        let summary =
            verify_numerical_appraisal_continuity(&db_path).expect("valid shadow db passes");
        assert_eq!((summary.input_axes, summary.output_axes), (18, 12));
        assert_eq!(
            summary.persona_numerical_digests.get("maya").map(String::as_str),
            Some(num_digest.as_str())
        );
        assert_eq!(
            summary.model_numerical_digest,
            summary.workspace_numerical_digest
        );
        assert_eq!(
            summary.workspace_numerical_digest,
            compute_workspace_numerical_digest(&contract_digest, &summary.persona_numerical_digests)
        );

        // Corrupt the AdoptionRecord numerical_digest -> must fail closed.
        let conn = Connection::open(&db_path).expect("open db");
        let bad_adoption = make_test_adoption(
            "maya",
            1,
            &model_digest,
            "0000000000000000000000000000000000000000000000000000000000000000",
        );
        let bad_bytes = serde_json::to_vec(&bad_adoption).expect("serialize bad adoption");
        conn.execute(
            "INSERT OR IGNORE INTO objects(digest, media, bytes) VALUES('bad_adoption_digest', 'application/json', ?1)",
            rusqlite::params![bad_bytes],
        )
        .expect("insert bad adoption obj");
        conn.execute(
            "UPDATE heads SET digest = 'bad_adoption_digest' WHERE kind = 'adoption' AND id = 'maya-e1'",
            [],
        )
        .expect("update adoption head");
        drop(conn);

        let err = verify_numerical_appraisal_continuity(&db_path)
            .expect_err("mismatched adoption numerical_digest must fail canary continuity");
        assert!(
            err.contains("numerical_digest mismatch"),
            "unexpected error: {err}"
        );

        // Remove the AdoptionRecord for active epoch=1 persona -> must fail closed.
        let conn = Connection::open(&db_path).expect("reopen db");
        conn.execute(
            "DELETE FROM heads WHERE kind = 'adoption' AND id = 'maya-e1'",
            [],
        )
        .expect("delete adoption head");
        drop(conn);

        let missing_err = verify_numerical_appraisal_continuity(&db_path)
            .expect_err("missing adoption record for epoch > 0 must fail closed");
        assert!(
            missing_err.contains("missing required adoption record"),
            "unexpected missing adoption error: {missing_err}"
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
    fn canary_require_awake_rejects_degraded_no_wire() {
        use crate::neural::bootstrap::{BootstrapPhase, SustainingBrainSource};

        let degraded = SustainingBrainSource::DegradedNoWire {
            reason: "no wire configured".to_owned(),
        };
        let err = check_canary_require_awake(BootstrapPhase::PersonaAwake, &degraded)
            .expect_err("DegradedNoWire must fail --require-awake");
        assert!(err.contains("DegradedNoWire"), "unexpected error: {err}");

        let live = SustainingBrainSource::LocalLlmLoopback {
            endpoint_base: "http://127.0.0.1:18080/v1".to_owned(),
            model: Some("local-model".to_owned()),
        };
        assert!(check_canary_require_awake(BootstrapPhase::PersonaAwake, &live).is_ok());
        assert!(check_canary_require_awake(BootstrapPhase::Cold, &live).is_err());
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
            "src/auth.rs",
            "SRC/AUTH.RS",
            "src/auth/vault.rs",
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
            "src/neural/assessment.rs",
            "src/neural/assessment/arm.rs",
            "src/neural/character.rs",
            "src/neural/character_paths.rs",
            "src/neural/adoption.rs",
            "src/neural/development.rs",
            "src/neural/context/read_scope.rs",
            "src/neural/revision_uses/mod.rs",
            "src/fabric.rs",
            "src/neural/runner.rs",
            "src/neural/runner/pdf.rs",
            "src/neural/operations.rs",
            "src/neural/operations/capture.rs",
            "src/neural/store.rs",
            "src/store.rs",
            "src/neural/protocol.rs",
            "src/neural/web_handoff.rs",
            "src/protocol/mcp.rs",
            "src/process_control.rs",
            "extensions/gemini-acp-bridge/manifest.json",
            "scripts/browser_acp_bridge.py",
            "rust-toolchain",
            "rust-toolchain.toml",
            "src/main.rs",
            "src/lib.rs",
            "src/bin/personas-desktop.rs",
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

    #[test]
    fn git_diff_raw_z_firewall_rejects_symlinks_and_checks_both_rename_endpoints() {
        let allowed_diff = b":100644 100644 1111111 2222222 M\0src/neural/tray.rs\0";
        let changed = assert_git_diff_raw_z_respects_constitutional_firewall(allowed_diff)
            .expect("allowed diff passes");
        assert_eq!(changed, vec!["src/neural/tray.rs".to_owned()]);

        // Symlink creation must be rejected even on an otherwise allowed path.
        let symlink_add = b":000000 120000 0000000 2222222 A\0src/neural/tray.rs\0";
        let sym_err = assert_git_diff_raw_z_respects_constitutional_firewall(symlink_add)
            .expect_err("symlink addition must be rejected");
        assert!(sym_err.contains("symlink"), "unexpected error: {sym_err}");

        // Rename FROM protected path to allowed path must be rejected.
        let rename_from_protected =
            b":100644 100644 1111111 2222222 R100\0src/auth.rs\0src/neural/tray.rs\0";
        assert!(
            assert_git_diff_raw_z_respects_constitutional_firewall(rename_from_protected).is_err(),
            "rename from protected path must be blocked"
        );

        // Rename FROM allowed path TO protected path must be rejected.
        let rename_to_protected =
            b":100644 100644 1111111 2222222 R095\0src/neural/tray.rs\0src/neural/character.rs\0";
        assert!(
            assert_git_diff_raw_z_respects_constitutional_firewall(rename_to_protected).is_err(),
            "rename to protected path must be blocked"
        );

        // Rename between two allowed paths passes and returns both endpoints.
        let allowed_rename =
            b":100644 100644 1111111 2222222 R100\0src/neural/tray.rs\0src/neural/footprint.rs\0";
        let renamed = assert_git_diff_raw_z_respects_constitutional_firewall(allowed_rename)
            .expect("allowed rename passes");
        assert_eq!(
            renamed,
            vec![
                "src/neural/tray.rs".to_owned(),
                "src/neural/footprint.rs".to_owned()
            ]
        );
    }
}
