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

pub const MAX_FORGE_PRS_PER_DAY: usize = 3;
pub const MAX_FAILED_RETRIES_PER_FINGERPRINT_24H: usize = 1;
pub const BINARY_HEALTH_WATCHDOG_SECS: u64 = 15;

/// Isolated out-of-tree git worktree for candidate self-evolution patches.
/// Automatically removes the worktree on `Drop`.
pub struct EvolutionWorktree {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch_name: String,
}

impl EvolutionWorktree {
    pub fn create(repo_root: &Path, id: &str, slug: &str) -> Result<Self, String> {
        let clean_slug: String = slug
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
            .take(32)
            .collect();
        let branch_name = format!("evolve/{id}-{clean_slug}");
        let worktree_path = std::env::temp_dir().join(format!("ai-personas-evo-{id}"));
        let status = Command::new("git")
            .current_dir(repo_root)
            .args([
                "worktree",
                "add",
                "-b",
                &branch_name,
                &worktree_path.to_string_lossy(),
                "HEAD",
            ])
            .status()
            .map_err(|e| format!("failed to spawn git worktree add: {e}"))?;
        if !status.success() {
            return Err(format!("git worktree add failed with status {status}"));
        }
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            worktree_path,
            branch_name,
        })
    }
}

impl Drop for EvolutionWorktree {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .current_dir(&self.repo_root)
            .args([
                "worktree",
                "remove",
                "--force",
                &self.worktree_path.to_string_lossy(),
            ])
            .status();
    }
}

/// Online consistent snapshot of an active WAL `neural.sqlite` database using
/// `rusqlite::backup::Backup` followed by `PRAGMA quick_check`. Never uses `fs::copy`.
pub fn snapshot_wal_database(src_db_path: &Path, dst_db_path: &Path) -> Result<(), String> {
    let src = Connection::open_with_flags(src_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open source WAL db failed: {e}"))?;
    let mut dst = Connection::open(dst_db_path)
        .map_err(|e| format!("open destination shadow db failed: {e}"))?;
    {
        let backup = Backup::new(&src, &mut dst)
            .map_err(|e| format!("rusqlite Backup::new failed: {e}"))?;
        backup
            .step(-1)
            .map_err(|e| format!("rusqlite Backup::step(-1) failed: {e}"))?;
    }
    let check: String = dst
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|e| format!("shadow db PRAGMA quick_check failed: {e}"))?;
    if check != "ok" {
        return Err(format!("shadow db integrity check failed: {check}"));
    }
    Ok(())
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

/// Deterministic `ai-personas forge-verify --shadow-db <path>` verification gate.
pub fn forge_verify_shadow_db(shadow_db_path: &Path) -> Result<ForgeVerifyReport, String> {
    let db = Connection::open_with_flags(shadow_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("failed to open shadow db {}: {e}", shadow_db_path.display()))?;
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

/// Run the exact `.github/workflows/ci.yml` compile gates inside an isolated evolution worktree.
pub fn run_ci_compile_gate(worktree_dir: &Path) -> Result<(), String> {
    let gates: &[&[&str]] = &[
        &["check", "--locked", "--release", "--features", "desktop", "--bins"],
        &["check", "--locked", "--release", "--bins"],
    ];
    for args in gates {
        let status = Command::new("cargo")
            .current_dir(worktree_dir)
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

/// Atomically swap `current_bin` -> `current_bin.prev` and move `new_bin` -> `current_bin`.
pub fn atomic_swap_binary(current_bin: &Path, new_bin: &Path) -> Result<PathBuf, String> {
    let prev_bin = current_bin.with_extension("prev");
    if current_bin.exists() {
        std::fs::rename(current_bin, &prev_bin)
            .map_err(|e| format!("failed to archive previous binary: {e}"))?;
    }
    if let Err(e) = std::fs::rename(new_bin, current_bin) {
        if prev_bin.exists() {
            let _ = std::fs::rename(&prev_bin, current_bin);
        }
        return Err(format!("failed to install new binary: {e}"));
    }
    Ok(prev_bin)
}

/// Roll back `current_bin` from `current_bin.prev` if the 15-second post-restart health sentinel fails.
pub fn rollback_binary(current_bin: &Path) -> Result<(), String> {
    let prev_bin = current_bin.with_extension("prev");
    if !prev_bin.exists() {
        return Err(format!("rollback binary {} not found", prev_bin.display()));
    }
    std::fs::rename(&prev_bin, current_bin)
        .map_err(|e| format!("failed to restore previous binary: {e}"))?;
    Ok(())
}
