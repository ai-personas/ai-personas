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

/// Constitutional Tier-B protected paths that autonomous Level-2 self-evolution may NEVER
/// modify without explicit out-of-band human PR review.
pub const PROTECTED_CONSTITUTIONAL_PREFIXES: &[&str] = &[
    "src/neural/evolution.rs",
    "src/secret_hygiene.rs",
    "src/auth/",
    "src/neural/workcell.rs",
    "src/neural/mcp_gateway.rs",
    "src/protocol/acp.rs",
    "src/persona_model.rs",
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
    ".github/",
];

pub fn assert_patch_respects_constitutional_firewall(changed_paths: &[String]) -> Result<(), String> {
    for raw in changed_paths {
        let norm = raw.trim().replace('\\', "/");
        for prefix in PROTECTED_CONSTITUTIONAL_PREFIXES {
            if norm == *prefix || (prefix.ends_with('/') && norm.starts_with(prefix)) {
                return Err(format!(
                    "constitutional firewall blocks autonomous modification of protected path '{norm}' (requires human PR review)"
                ));
            }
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

/// Online consistent snapshot of an active WAL `neural.sqlite` database using
/// `rusqlite::backup::Backup` followed by `PRAGMA quick_check`. Never uses `fs::copy`.
pub fn snapshot_wal_database(src_db_path: &Path, dst_db_path: &Path) -> Result<(), String> {
    let result = (|| -> Result<(), String> {
        let src = Connection::open_with_flags(src_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .or_else(|_| {
                let encoded = src_db_path
                    .to_string_lossy()
                    .replace('%', "%25")
                    .replace('?', "%3F")
                    .replace('#', "%23");
                let uri = format!("file:{encoded}?immutable=1");
                Connection::open_with_flags(
                    uri,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
                )
            })
            .map_err(|e| format!("open source WAL db failed: {e}"))?;
        let _ = src.busy_timeout(std::time::Duration::from_secs(10));
        let mut dst = Connection::open(dst_db_path)
            .map_err(|e| format!("open destination shadow db failed: {e}"))?;
        let _ = dst.busy_timeout(std::time::Duration::from_secs(10));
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
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(dst_db_path);
        let _ = std::fs::remove_file(format!("{}-wal", dst_db_path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", dst_db_path.display()));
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

/// Deterministic `ai-personas forge-verify --shadow-db <path>` verification gate.
pub fn forge_verify_shadow_db(shadow_db_path: &Path) -> Result<ForgeVerifyReport, String> {
    let db = Connection::open_with_flags(shadow_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .or_else(|_| {
            let encoded = shadow_db_path
                .to_string_lossy()
                .replace('%', "%25")
                .replace('?', "%3F")
                .replace('#', "%23");
            let uri = format!("file:{encoded}?immutable=1");
            Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            )
        })
        .map_err(|e| format!("failed to open shadow db {}: {e}", shadow_db_path.display()))?;
    let _ = db.busy_timeout(std::time::Duration::from_secs(5));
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
    let mut name = current_bin.as_os_str().to_os_string();
    name.push(".prev");
    PathBuf::from(name)
}

fn move_file_atomic_cross_fs(src: &Path, dst: &Path) -> Result<(), String> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(e.raw_os_error(), Some(18) | Some(17))
                || (cfg!(windows) && e.kind() == std::io::ErrorKind::AlreadyExists) =>
        {
            let parent = dst.parent().unwrap_or_else(|| Path::new("."));
            let tmp_name = format!(
                ".{}.swap.{}.tmp",
                dst.file_name().and_then(|n| n.to_str()).unwrap_or("bin"),
                std::process::id()
            );
            let tmp_dst = parent.join(tmp_name);
            let copy_res = (|| -> std::io::Result<()> {
                let mut from = std::fs::File::open(src)?;
                let mut to = std::fs::File::create(&tmp_dst)?;
                std::io::copy(&mut from, &mut to)?;
                let perms = from.metadata()?.permissions();
                let _ = to.set_permissions(perms);
                to.sync_all()?;
                drop(to);
                #[cfg(windows)]
                if dst.exists() {
                    let _ = std::fs::remove_file(dst);
                }
                std::fs::rename(&tmp_dst, dst)?;
                Ok(())
            })();
            if let Err(copy_err) = copy_res {
                let _ = std::fs::remove_file(&tmp_dst);
                return Err(format!(
                    "cross-fs atomic move {} -> {} failed: {copy_err}",
                    src.display(),
                    dst.display()
                ));
            }
            let _ = std::fs::remove_file(src);
            Ok(())
        }
        Err(e) => Err(format!("rename {} -> {} failed: {e}", src.display(), dst.display())),
    }
}

/// Atomically swap `current_bin` -> `<current_bin>.prev` and move `new_bin` -> `current_bin`.
pub fn atomic_swap_binary(current_bin: &Path, new_bin: &Path) -> Result<PathBuf, String> {
    let prev_bin = prev_binary_path(current_bin);
    if current_bin.exists() {
        move_file_atomic_cross_fs(current_bin, &prev_bin)
            .map_err(|e| format!("failed to archive previous binary: {e}"))?;
    }
    if let Err(e) = move_file_atomic_cross_fs(new_bin, current_bin) {
        if prev_bin.exists() {
            let _ = move_file_atomic_cross_fs(&prev_bin, current_bin);
        }
        return Err(format!("failed to install new binary: {e}"));
    }
    Ok(prev_bin)
}

/// Roll back `current_bin` from `<current_bin>.prev` if the 15-second post-restart health sentinel fails.
pub fn rollback_binary(current_bin: &Path) -> Result<(), String> {
    let prev_bin = prev_binary_path(current_bin);
    if !prev_bin.exists() {
        return Err(format!("rollback binary {} not found", prev_bin.display()));
    }
    move_file_atomic_cross_fs(&prev_bin, current_bin)
        .map_err(|e| format!("failed to restore previous binary: {e}"))?;
    Ok(())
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

fn verify_numerical_appraisal_continuity() -> Result<(String, usize, usize, String), String> {
    use crate::persona_model::{Appraisal, FeatureContract, FeatureValue, ModelPackage, Parameter, Tensor};
    let contract = FeatureContract::standard();
    contract.validate()?;
    let inputs = contract.inputs.len();
    let outputs = contract.outputs.len();
    if inputs != 18 || outputs != 12 {
        return Err(format!("expected 18->12 FeatureContract, got {inputs}->{outputs}"));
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
    let eval = model.evaluate(
        &contract,
        &Appraisal {
            features,
            reconsideration: None,
        },
    )?;
    if eval.outputs.len() != outputs {
        return Err("canary evaluation output dimension mismatch".to_owned());
    }
    let numerical_digest = model.numerical_digest(&contract)?;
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
        verify_numerical_appraisal_continuity()?;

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
