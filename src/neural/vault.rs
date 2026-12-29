//! Persistent cross-workspace Studio persona vault.
//!
//! Stores canonicalized adopted character compass packages (`ModelPackage`) keyed
//! by validated `persona_id` with anti-downgrade cumulative epoch tracking.
use super::{failure, now, protocol::Persona, Result};
use crate::persona_model::{FeatureContract, ModelPackage};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub const VAULT_ENTRY_SCHEMA: &str = "ai-personas-vault-entry/v1";
const MAX_PERSONA_ID_LEN: usize = 128;
const MAX_VAULT_ENTRY_BYTES: u64 = 1_048_576;
const VAULT_LOCK_TIMEOUT_SECS: u64 = 5;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VaultEntry {
    pub schema: String,
    pub persona_id: String,
    pub label: String,
    pub seed: String,
    #[serde(default)]
    pub seed_author: String,
    #[serde(default)]
    pub seed_sha256: String,
    pub epoch: u64,
    #[serde(default)]
    pub workspace_epoch: u64,
    #[serde(default)]
    pub wrapper_digest: String,
    #[serde(default)]
    pub numerical_digest: String,
    pub package: ModelPackage,
    pub updated_unix: i64,
    #[serde(default)]
    pub source_workspace: String,
    #[serde(default)]
    pub last_transition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<String>,
}

impl VaultEntry {
    pub fn summary(&self) -> VaultSummary {
        VaultSummary {
            persona_id: self.persona_id.clone(),
            label: self.label.clone(),
            epoch: self.epoch,
            numerical_digest: self.numerical_digest.clone(),
            updated_unix: self.updated_unix,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSummary {
    pub persona_id: String,
    pub label: String,
    pub epoch: u64,
    pub numerical_digest: String,
    pub updated_unix: i64,
}

#[derive(Clone, Debug)]
pub struct VaultAdoptionExport {
    pub persona: Persona,
    pub package: ModelPackage,
    pub prior_numerical_digest: Option<String>,
    pub transition: String,
    pub reason: Option<String>,
    pub workspace_root: PathBuf,
}

fn is_windows_reserved_device_name(id: &str) -> bool {
    matches!(
        id,
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// Strict `persona_id` validator (`^[a-z0-9][a-z0-9_-]*$`, `<= 128` bytes,
/// excluding Windows reserved DOS device names), ruling out any path separator,
/// drive prefix, hidden file, or traversal segment.
pub fn validate_persona_id(persona_id: &str) -> Result<()> {
    let bytes = persona_id.as_bytes();
    if bytes.len() > MAX_PERSONA_ID_LEN {
        return Err(failure(format!(
            "Invalid vault persona ID {persona_id:?}: exceeds maximum length of {MAX_PERSONA_ID_LEN} bytes"
        )));
    }
    let valid_first = bytes
        .first()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let valid_rest = bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if !valid_first || !valid_rest {
        return Err(failure(format!(
            "Invalid vault persona ID {persona_id:?}: must match ^[a-z0-9][a-z0-9_-]*$"
        )));
    }
    if is_windows_reserved_device_name(persona_id) {
        return Err(failure(format!(
            "Invalid vault persona ID {persona_id:?}: Windows reserved device name is not allowed"
        )));
    }
    Ok(())
}

/// Resolve the persistent Studio persona vault directory.
///
/// Precedence:
/// 1. `AI_PERSONAS_VAULT_DIR`: `"0" | "off" | "none" | "disabled"` disables the
///    vault (`None`); any other non-empty value overrides the directory.
/// 2. Under `#[cfg(test)]`: returns `None` when `AI_PERSONAS_VAULT_DIR` is unset
///    so unit and integration tests never pollute `~/.local/share`.
/// 3. Production defaults: `$XDG_DATA_HOME/ai-personas/persona-vault`, then
///    (Windows) `%LOCALAPPDATA%\ai-personas\persona-vault`, then
///    `~/.local/share/ai-personas/persona-vault`.
pub fn default_vault_dir() -> Option<PathBuf> {
    if let Some(raw_os) = std::env::var_os("AI_PERSONAS_VAULT_DIR") {
        if let Some(raw) = raw_os.to_str() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                if matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "0" | "off" | "none" | "disabled"
                ) {
                    return None;
                }
                return Some(PathBuf::from(trimmed));
            }
        } else if !raw_os.is_empty() {
            return Some(PathBuf::from(raw_os));
        }
    }

    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return Some(xdg.join("ai-personas").join("persona-vault"));
        }
        #[cfg(windows)]
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            return Some(local_app_data.join("ai-personas").join("persona-vault"));
        }
        crate::platform::home_dir().map(|home| {
            home.join(".local")
                .join("share")
                .join("ai-personas")
                .join("persona-vault")
        })
    }
}

fn entry_path(dir: &Path, persona_id: &str) -> Result<PathBuf> {
    validate_persona_id(persona_id)?;
    Ok(dir.join(format!("{persona_id}.json")))
}

/// Atomically persist an adopted persona compass model into the default vault
/// directory (when enabled), applying the anti-downgrade cumulative epoch rule.
///
/// Returns `Ok(None)` when the vault is disabled or when the anti-downgrade
/// guard preserves an existing mature E2+ entry against a fresh E1 overwrite.
pub fn save_adopted_persona(export: &VaultAdoptionExport) -> Result<Option<PathBuf>> {
    let Some(dir) = default_vault_dir() else {
        return Ok(None);
    };
    save_adopted_persona_in(&dir, export)
}

struct VaultLockGuard {
    file: std::fs::File,
}

impl Drop for VaultLockGuard {
    fn drop(&mut self) {
        crate::platform::unlock_file(&self.file);
    }
}

fn acquire_persona_lock(dir: &Path, persona_id: &str) -> Result<VaultLockGuard> {
    validate_persona_id(persona_id)?;
    let lock_path = dir.join(format!(".{persona_id}.lock"));
    if let Ok(meta) = std::fs::symlink_metadata(&lock_path) {
        if crate::platform::is_reparse_or_symlink(&meta) || !meta.file_type().is_file() {
            return Err(failure(format!(
                "Refusing to lock symlink or non-regular vault lockfile {}",
                lock_path.display()
            )));
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(&lock_path)?;
    let fd_meta = file.metadata()?;
    if !fd_meta.file_type().is_file() {
        return Err(failure(format!(
            "Refusing to lock non-regular vault lockfile {}",
            lock_path.display()
        )));
    }
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(VAULT_LOCK_TIMEOUT_SECS);
    loop {
        match crate::platform::try_lock_exclusive(&file) {
            Ok(true) => return Ok(VaultLockGuard { file }),
            Ok(false) => {
                if std::time::Instant::now() >= deadline {
                    return Err(failure(format!(
                        "Timed out waiting for exclusive vault lock {}",
                        lock_path.display()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Atomically persist an adopted persona compass model into `dir`.
pub fn save_adopted_persona_in(
    dir: &Path,
    export: &VaultAdoptionExport,
) -> Result<Option<PathBuf>> {
    validate_persona_id(&export.persona.id)?;
    let contract = FeatureContract::standard();
    let mut package = export.package.clone();
    if package.persona != export.persona.id {
        return Err(failure(format!(
            "Vault export package owner '{}' does not match persona '{}'",
            package.persona, export.persona.id
        )));
    }
    package.predecessor = None;
    package.validate(&contract).map_err(failure)?;
    package.canonicalize();
    package.validate(&contract).map_err(failure)?;
    let wrapper_digest = package.digest().map_err(failure)?;
    let numerical_digest = package.numerical_digest(&contract).map_err(failure)?;

    crate::platform::create_private_dir_all(dir)?;
    let _lock = acquire_persona_lock(dir, &export.persona.id)?;

    let workspace_epoch = export.persona.epoch;
    let existing = load_entry_from(dir, &export.persona.id)?;
    let vault_epoch = match existing.as_ref() {
        Some(prev)
            if export.prior_numerical_digest.as_deref()
                == Some(prev.numerical_digest.as_str())
                && numerical_digest != prev.numerical_digest
                && export.transition != "rollback" =>
        {
            prev.epoch.saturating_add(1).max(workspace_epoch)
        }
        Some(prev) if workspace_epoch > prev.epoch && export.transition != "rollback" => {
            workspace_epoch
        }
        Some(prev)
            if export.transition == "rollback"
                && workspace_epoch > prev.epoch
                && export.prior_numerical_digest.as_deref()
                    == Some(prev.numerical_digest.as_str()) =>
        {
            workspace_epoch
        }
        Some(_) => {
            return Ok(None);
        }
        None => workspace_epoch.max(1),
    };

    let entry = VaultEntry {
        schema: VAULT_ENTRY_SCHEMA.to_owned(),
        persona_id: export.persona.id.clone(),
        label: export.persona.label.clone(),
        seed: export.persona.seed.clone(),
        seed_author: export.persona.seed_author.clone(),
        seed_sha256: crate::store::sha256_bytes(export.persona.seed.as_bytes()),
        epoch: vault_epoch,
        workspace_epoch,
        wrapper_digest,
        numerical_digest,
        package,
        updated_unix: now(),
        source_workspace: export.workspace_root.display().to_string(),
        last_transition: export.transition.clone(),
        last_reason: export
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    };

    let path = entry_path(dir, &export.persona.id)?;
    let bytes = serde_json::to_vec_pretty(&entry)?;
    if bytes.len() as u64 > MAX_VAULT_ENTRY_BYTES {
        return Err(failure(format!(
            "Vault entry for '{}' exceeds maximum allowed size ({} > {} bytes)",
            export.persona.id,
            bytes.len(),
            MAX_VAULT_ENTRY_BYTES
        )));
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(&format!(".vault-{}-", export.persona.id))
        .suffix(".json.tmp")
        .tempfile_in(dir)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path)
        .map_err(|e| failure(format!("failed to persist vault entry {}: {}", path.display(), e.error)))?;
    #[cfg(unix)]
    if let Ok(dir_handle) = std::fs::File::open(dir) {
        let _ = dir_handle.sync_all();
    }
    Ok(Some(path))
}

/// Load and validate a persona entry from the default vault directory.
pub fn load_entry(persona_id: &str) -> Result<Option<VaultEntry>> {
    validate_persona_id(persona_id)?;
    let Some(dir) = default_vault_dir() else {
        return Ok(None);
    };
    load_entry_from(&dir, persona_id)
}

/// Load and validate a persona entry from `dir` against `FeatureContract::standard()`.
pub fn load_entry_from(dir: &Path, persona_id: &str) -> Result<Option<VaultEntry>> {
    let path = entry_path(dir, persona_id)?;
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if crate::platform::is_reparse_or_symlink(&meta) || !meta.file_type().is_file() {
        return Err(failure(format!(
            "Refusing to read symlink or non-regular vault entry {}",
            path.display()
        )));
    }
    if meta.len() > MAX_VAULT_ENTRY_BYTES {
        return Err(failure(format!(
            "Vault entry {} exceeds maximum allowed size ({} > {} bytes)",
            path.display(),
            meta.len(),
            MAX_VAULT_ENTRY_BYTES
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(&path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let fd_meta = file.metadata()?;
    if !fd_meta.file_type().is_file() {
        return Err(failure(format!(
            "Refusing to read non-regular vault entry {}",
            path.display()
        )));
    }
    if fd_meta.len() > MAX_VAULT_ENTRY_BYTES {
        return Err(failure(format!(
            "Vault entry {} exceeds maximum allowed size ({} > {} bytes)",
            path.display(),
            fd_meta.len(),
            MAX_VAULT_ENTRY_BYTES
        )));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(fd_meta.len()).unwrap_or(0));
    file.take(MAX_VAULT_ENTRY_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_VAULT_ENTRY_BYTES {
        return Err(failure(format!(
            "Vault entry {} exceeds maximum allowed size ({} bytes)",
            path.display(),
            MAX_VAULT_ENTRY_BYTES
        )));
    }
    let value = crate::files::parse_json_unique(&bytes)
        .map_err(|e| failure(format!("Vault entry JSON ({}): {e}", path.display())))?;
    let mut entry: VaultEntry = serde_json::from_value(value)?;
    if entry.schema != VAULT_ENTRY_SCHEMA {
        return Err(failure(format!(
            "Unsupported vault entry schema {:?} in {}",
            entry.schema,
            path.display()
        )));
    }
    validate_persona_id(&entry.persona_id)?;
    if entry.persona_id != persona_id {
        return Err(failure(format!(
            "Vault entry persona_id '{}' does not match expected '{}'",
            entry.persona_id, persona_id
        )));
    }
    if entry.epoch == 0 {
        return Err(failure(format!(
            "Vault entry '{}' has invalid epoch 0",
            entry.persona_id
        )));
    }
    let actual_seed_sha256 = crate::store::sha256_bytes(entry.seed.as_bytes());
    if !entry.seed_sha256.is_empty() && entry.seed_sha256 != actual_seed_sha256 {
        return Err(failure(format!(
            "Vault entry seed_sha256 mismatch for '{}'",
            entry.persona_id
        )));
    }
    entry.seed_sha256 = actual_seed_sha256;
    if entry.package.predecessor.is_some() {
        return Err(failure(format!(
            "Vault entry '{}' package must not retain a workspace predecessor digest",
            entry.persona_id
        )));
    }
    let contract = FeatureContract::standard();
    entry.package.validate(&contract).map_err(failure)?;
    if entry.package.persona != entry.persona_id {
        return Err(failure(format!(
            "Vault entry package owner '{}' does not match persona_id '{}'",
            entry.package.persona, entry.persona_id
        )));
    }
    entry.package.canonicalize();
    entry.package.validate(&contract).map_err(failure)?;
    let actual_numerical = entry.package.numerical_digest(&contract).map_err(failure)?;
    if !entry.numerical_digest.is_empty() && entry.numerical_digest != actual_numerical {
        return Err(failure(format!(
            "Vault entry numerical_digest mismatch for '{}'",
            entry.persona_id
        )));
    }
    entry.numerical_digest = actual_numerical;
    let actual_wrapper = entry.package.digest().map_err(failure)?;
    if !entry.wrapper_digest.is_empty() && entry.wrapper_digest != actual_wrapper {
        return Err(failure(format!(
            "Vault entry wrapper_digest mismatch for '{}'",
            entry.persona_id
        )));
    }
    entry.wrapper_digest = actual_wrapper;
    Ok(Some(entry))
}

/// List valid persona summaries in the default vault directory (non-panicking,
/// ignoring unreadable or corrupt files).
pub fn list_summaries() -> BTreeMap<String, VaultSummary> {
    let Some(dir) = default_vault_dir() else {
        return BTreeMap::new();
    };
    list_summaries_in(&dir)
}

/// List valid persona summaries in `dir` (non-panicking, ignoring corrupt files).
pub fn list_summaries_in(dir: &Path) -> BTreeMap<String, VaultSummary> {
    let mut out = BTreeMap::new();
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return out;
    };
    for dir_entry in read_dir.flatten() {
        let path = dir_entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if crate::platform::is_reparse_or_symlink(&meta)
            || !meta.file_type().is_file()
            || meta.len() > MAX_VAULT_ENTRY_BYTES
        {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let Some(stem) = file_name.strip_suffix(".json") else {
            continue;
        };
        if validate_persona_id(stem).is_err() {
            continue;
        }
        if let Ok(Some(entry)) = load_entry_from(dir, stem) {
            let summary = entry.summary();
            out.insert(summary.persona_id.clone(), summary);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::protocol::PersonaOrigin;
    use crate::persona_model::{Parameter, Tensor};
    use std::ffi::OsString;

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::fabric::test_env_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    struct EnvVarGuard {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, val: Option<&str>) -> Self {
            let prev = std::env::var_os(key);
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
            Self { key, prev }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.prev.as_deref() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn sample_persona(id: &str, epoch: u64) -> Persona {
        Persona {
            id: id.to_owned(),
            label: format!("Persona {id}"),
            seed: "Methodical systems architect focused on verifiable invariants.".to_owned(),
            seed_author: "operator".to_owned(),
            origin: PersonaOrigin::FreshSeed,
            model: Some("deadbeef".to_owned()),
            epoch,
            lifecycle: "active".to_owned(),
            provider: crate::provider::DirectSettings::acp("auto", "default"),
        }
    }

    fn sample_package(persona: &str, bias_val: f64, predecessor: Option<&str>) -> ModelPackage {
        let contract = FeatureContract::standard();
        ModelPackage {
            version: 1,
            persona: persona.to_owned(),
            contract: contract.digest().expect("standard contract digest"),
            predecessor: predecessor.map(ToOwned::to_owned),
            hidden_units: 0,
            parameters: vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: bias_val,
            }],
            intent: format!("compass weights ({bias_val})"),
            evidence: vec!["experience:event-1@1".to_owned()],
        }
    }

    #[test]
    fn cfg_test_gate_disables_default_vault_unless_env_set() {
        let _lock = env_lock();
        {
            let _g = EnvVarGuard::set("AI_PERSONAS_VAULT_DIR", None);
            assert_eq!(default_vault_dir(), None);
        }
        for disabled in ["0", "off", "OFF", "none", "disabled", " Disabled "] {
            let _g = EnvVarGuard::set("AI_PERSONAS_VAULT_DIR", Some(disabled));
            assert_eq!(
                default_vault_dir(),
                None,
                "expected disabled for {disabled:?}"
            );
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_str = dir.path().to_str().expect("utf8 path");
        let _g = EnvVarGuard::set("AI_PERSONAS_VAULT_DIR", Some(dir_str));
        assert_eq!(default_vault_dir(), Some(dir.path().to_path_buf()));
    }

    #[test]
    fn strict_persona_id_validation_rejects_traversal() {
        assert!(validate_persona_id("ada").is_ok());
        assert!(validate_persona_id("lead_1-alpha").is_ok());
        assert!(validate_persona_id("0agent").is_ok());

        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "-leading-dash",
            "_leading_underscore",
            "UpperCase",
            "has space",
            "ada.json",
        ] {
            assert!(
                validate_persona_id(bad).is_err(),
                "expected invalid persona_id: {bad:?}"
            );
            assert!(load_entry(bad).is_err());
        }
    }

    #[test]
    fn vault_e0_to_e1_to_e2_antidowngrade_and_imported_e3_cumulative_bump() {
        let _lock = env_lock();
        let vault_tmp = tempfile::tempdir().expect("vault tempdir");
        let _env = EnvVarGuard::set(
            "AI_PERSONAS_VAULT_DIR",
            Some(vault_tmp.path().to_str().expect("utf8 vault path")),
        );
        let contract = FeatureContract::standard();

        // 1. E0 -> E1 initial activation export (clears predecessor to None).
        let pkg_e1 = sample_package("ada", 0.25, Some("ancestor-digest-should-be-cleared"));
        let d1 = pkg_e1.numerical_digest(&contract).expect("d1");
        let export_e1 = VaultAdoptionExport {
            persona: sample_persona("ada", 1),
            package: pkg_e1,
            prior_numerical_digest: None,
            transition: "initial_activation".to_owned(),
            reason: Some("Initial compass activation".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-alpha"),
        };
        let saved_e1 = save_adopted_persona(&export_e1)
            .expect("save e1")
            .expect("vault path");
        assert!(saved_e1.exists());

        let loaded_e1 = load_entry("ada")
            .expect("load e1")
            .expect("e1 entry present");
        assert_eq!(loaded_e1.schema, VAULT_ENTRY_SCHEMA);
        assert_eq!(loaded_e1.persona_id, "ada");
        assert_eq!(loaded_e1.epoch, 1);
        assert_eq!(loaded_e1.workspace_epoch, 1);
        assert_eq!(loaded_e1.numerical_digest, d1);
        assert_eq!(loaded_e1.package.predecessor, None);
        assert_eq!(
            loaded_e1.seed_sha256,
            crate::store::sha256_bytes(export_e1.persona.seed.as_bytes())
        );

        // 2. E1 -> E2 revision bump in same workspace.
        let pkg_e2 = sample_package("ada", 0.50, Some(&loaded_e1.wrapper_digest));
        let d2 = pkg_e2.numerical_digest(&contract).expect("d2");
        let export_e2 = VaultAdoptionExport {
            persona: sample_persona("ada", 2),
            package: pkg_e2,
            prior_numerical_digest: Some(d1.clone()),
            transition: "activation".to_owned(),
            reason: Some("Sharpened calibration after review".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-alpha"),
        };
        let saved_e2 = save_adopted_persona(&export_e2)
            .expect("save e2")
            .expect("vault path");
        assert_eq!(saved_e2, saved_e1);

        let loaded_e2 = load_entry("ada")
            .expect("load e2")
            .expect("e2 entry present");
        assert_eq!(loaded_e2.epoch, 2);
        assert_eq!(loaded_e2.workspace_epoch, 2);
        assert_eq!(loaded_e2.numerical_digest, d2);
        assert_eq!(loaded_e2.package.predecessor, None);

        // 3. Anti-downgrade guard: a separate fresh workspace activating E0 -> E1
        //    must NOT overwrite the mature E2 entry in the vault.
        let pkg_fresh_e1 = sample_package("ada", -0.15, None);
        let export_fresh = VaultAdoptionExport {
            persona: sample_persona("ada", 1),
            package: pkg_fresh_e1,
            prior_numerical_digest: None,
            transition: "initial_activation".to_owned(),
            reason: Some("Fresh workspace E1".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-fresh"),
        };
        let skipped = save_adopted_persona(&export_fresh).expect("skip without error");
        assert_eq!(skipped, None, "fresh E1 must not downgrade vault E2");

        let still_e2 = load_entry("ada")
            .expect("reload e2")
            .expect("e2 preserved");
        assert_eq!(still_e2.epoch, 2);
        assert_eq!(still_e2.numerical_digest, d2);

        // 4. E2 imported into a new workspace (starts at workspace E1 with d2),
        //    then patched to workspace E2 with prior_numerical_digest == d2 ->
        //    cumulative vault epoch bumps to E3!
        let pkg_e3 = sample_package("ada", 0.75, Some(&still_e2.wrapper_digest));
        let d3 = pkg_e3.numerical_digest(&contract).expect("d3");
        let export_imported_patch = VaultAdoptionExport {
            persona: sample_persona("ada", 2),
            package: pkg_e3,
            prior_numerical_digest: Some(d2.clone()),
            transition: "activation".to_owned(),
            reason: Some("Cross-workspace cumulative evolution".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-beta"),
        };
        let saved_e3 = save_adopted_persona(&export_imported_patch)
            .expect("save e3")
            .expect("vault path");
        assert_eq!(saved_e3, saved_e1);

        let loaded_e3 = load_entry("ada")
            .expect("load e3")
            .expect("e3 entry present");
        assert_eq!(loaded_e3.epoch, 3);
        assert_eq!(loaded_e3.workspace_epoch, 2);
        assert_eq!(loaded_e3.numerical_digest, d3);
        assert_eq!(loaded_e3.source_workspace, "/tmp/ws-beta");
        assert_eq!(loaded_e3.package.predecessor, None);

        // 5. list_summaries returns valid entries and ignores corrupt/temp files.
        std::fs::write(vault_tmp.path().join("corrupt.json"), b"{not valid json")
            .expect("write corrupt file");
        std::fs::write(vault_tmp.path().join(".tmp-hidden.json"), b"{}")
            .expect("write hidden file");
        let summaries = list_summaries();
        assert_eq!(summaries.len(), 1);
        let summary = summaries.get("ada").expect("ada summary");
        assert_eq!(summary.epoch, 3);
        assert_eq!(summary.numerical_digest, d3);
    }

    #[test]
    fn younger_workspace_e2_cannot_downgrade_existing_e5_vault_entry() {
        let vault_tmp = tempfile::tempdir().expect("vault tempdir");
        let contract = FeatureContract::standard();

        // Seed mature E5 entry in the vault.
        let pkg_e5 = sample_package("ada", 0.85, None);
        let d5 = pkg_e5.numerical_digest(&contract).expect("d5");
        let export_e5 = VaultAdoptionExport {
            persona: sample_persona("ada", 5),
            package: pkg_e5,
            prior_numerical_digest: None,
            transition: "activation".to_owned(),
            reason: Some("Mature E5 calibration".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-mature"),
        };
        assert!(save_adopted_persona_in(vault_tmp.path(), &export_e5)
            .expect("save e5")
            .is_some());

        // Younger divergent workspace activating at E2 must NOT downgrade E5.
        let pkg_young_e2 = sample_package("ada", 0.12, None);
        let export_young_e2 = VaultAdoptionExport {
            persona: sample_persona("ada", 2),
            package: pkg_young_e2,
            prior_numerical_digest: Some("divergent-prior-digest".to_owned()),
            transition: "activation".to_owned(),
            reason: Some("Younger workspace E2 activation".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-young"),
        };
        let skipped = save_adopted_persona_in(vault_tmp.path(), &export_young_e2)
            .expect("younger E2 activation should skip without error");
        assert_eq!(skipped, None, "younger E2 activation must not downgrade E5");

        // Younger rollback at E2 must also NOT downgrade E5.
        let pkg_rollback_e2 = sample_package("ada", -0.33, None);
        let export_rollback_e2 = VaultAdoptionExport {
            persona: sample_persona("ada", 2),
            package: pkg_rollback_e2,
            prior_numerical_digest: Some(d5.clone()),
            transition: "rollback".to_owned(),
            reason: Some("Younger workspace E2 rollback".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-young"),
        };
        let skipped_rb = save_adopted_persona_in(vault_tmp.path(), &export_rollback_e2)
            .expect("younger E2 rollback should skip without error");
        assert_eq!(skipped_rb, None, "younger E2 rollback must not downgrade E5");

        let preserved = load_entry_from(vault_tmp.path(), "ada")
            .expect("reload e5")
            .expect("e5 entry preserved");
        assert_eq!(preserved.epoch, 5);
        assert_eq!(preserved.numerical_digest, d5);

        // Unknown future schema must propagate Err and never be silently clobbered.
        let future_path = vault_tmp.path().join("future.json");
        let future_payload = br#"{"schema":"ai-personas-vault-entry/v99","persona_id":"future"}"#;
        std::fs::write(&future_path, future_payload).expect("write future schema");
        let export_future = VaultAdoptionExport {
            persona: sample_persona("future", 1),
            package: sample_package("future", 0.4, None),
            prior_numerical_digest: None,
            transition: "initial_activation".to_owned(),
            reason: Some("Must not clobber future schema".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-future"),
        };
        assert!(
            save_adopted_persona_in(vault_tmp.path(), &export_future).is_err(),
            "future schema error must propagate instead of overwriting"
        );
        assert_eq!(
            std::fs::read(&future_path).expect("read future file"),
            future_payload
        );
    }

    #[test]
    fn vault_hardening_rejects_reserved_ids_symlinks_epoch_zero_and_tampering() {
        // Windows reserved DOS device names and >128-byte IDs rejected.
        for reserved in ["con", "prn", "aux", "nul", "com1", "com9", "lpt1", "lpt9"] {
            assert!(
                validate_persona_id(reserved).is_err(),
                "expected Windows reserved name rejected: {reserved}"
            );
        }
        let max_valid = "a".repeat(MAX_PERSONA_ID_LEN);
        assert!(validate_persona_id(&max_valid).is_ok());
        let too_long = "a".repeat(MAX_PERSONA_ID_LEN + 1);
        assert!(validate_persona_id(&too_long).is_err());

        let vault_tmp = tempfile::tempdir().expect("vault tempdir");
        let export = VaultAdoptionExport {
            persona: sample_persona("ada", 2),
            package: sample_package("ada", 0.42, None),
            prior_numerical_digest: None,
            transition: "activation".to_owned(),
            reason: Some("Valid entry".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-valid"),
        };
        let valid_path = save_adopted_persona_in(vault_tmp.path(), &export)
            .expect("save valid")
            .expect("saved path");
        assert!(valid_path.is_file());
        let base_entry = load_entry_from(vault_tmp.path(), "ada")
            .expect("load valid")
            .expect("valid entry");

        // epoch == 0 rejected.
        let mut zero_epoch = base_entry.clone();
        zero_epoch.persona_id = "zeroepoch".to_owned();
        zero_epoch.package.persona = "zeroepoch".to_owned();
        zero_epoch.epoch = 0;
        zero_epoch.numerical_digest.clear();
        zero_epoch.wrapper_digest.clear();
        std::fs::write(
            vault_tmp.path().join("zeroepoch.json"),
            serde_json::to_vec_pretty(&zero_epoch).expect("serialize"),
        )
        .expect("write zeroepoch");
        assert!(load_entry_from(vault_tmp.path(), "zeroepoch").is_err());

        // Non-None package.predecessor rejected.
        let mut with_pred = base_entry.clone();
        with_pred.persona_id = "withpred".to_owned();
        with_pred.package.persona = "withpred".to_owned();
        with_pred.package.predecessor = Some("deadbeef".to_owned());
        with_pred.numerical_digest.clear();
        with_pred.wrapper_digest.clear();
        std::fs::write(
            vault_tmp.path().join("withpred.json"),
            serde_json::to_vec_pretty(&with_pred).expect("serialize"),
        )
        .expect("write withpred");
        assert!(load_entry_from(vault_tmp.path(), "withpred").is_err());

        // Tampered seed_sha256 rejected.
        let mut bad_seed_sha = base_entry.clone();
        bad_seed_sha.persona_id = "badseed".to_owned();
        bad_seed_sha.package.persona = "badseed".to_owned();
        bad_seed_sha.seed_sha256 = "0000000000000000".to_owned();
        bad_seed_sha.numerical_digest.clear();
        bad_seed_sha.wrapper_digest.clear();
        std::fs::write(
            vault_tmp.path().join("badseed.json"),
            serde_json::to_vec_pretty(&bad_seed_sha).expect("serialize"),
        )
        .expect("write badseed");
        assert!(load_entry_from(vault_tmp.path(), "badseed").is_err());

        // Oversized (> 1 MiB) vault entry rejected.
        let oversized_path = vault_tmp.path().join("oversize.json");
        std::fs::write(&oversized_path, vec![b' '; (MAX_VAULT_ENTRY_BYTES as usize) + 16])
            .expect("write oversize");
        assert!(load_entry_from(vault_tmp.path(), "oversize").is_err());

        // Symlinked vault entry rejected by load_entry_from and skipped by list_summaries_in.
        #[cfg(unix)]
        {
            let link_path = vault_tmp.path().join("linked.json");
            std::os::unix::fs::symlink(&valid_path, &link_path).expect("create symlink");
            assert!(
                load_entry_from(vault_tmp.path(), "linked").is_err(),
                "symlink vault entry must be rejected"
            );
            let summaries = list_summaries_in(vault_tmp.path());
            assert!(summaries.contains_key("ada"));
            assert!(!summaries.contains_key("linked"));
            assert!(!summaries.contains_key("zeroepoch"));
            assert!(!summaries.contains_key("oversize"));
        }
    }

    #[test]
    fn vault_prewrite_rejects_entries_exceeding_one_mib() {
        let vault_tmp = tempfile::tempdir().expect("vault tempdir");
        let mut big_persona = sample_persona("giant", 1);
        big_persona.seed = "x".repeat((MAX_VAULT_ENTRY_BYTES as usize) + 1024);
        let export = VaultAdoptionExport {
            persona: big_persona,
            package: sample_package("giant", 0.25, None),
            prior_numerical_digest: None,
            transition: "initial_activation".to_owned(),
            reason: Some("Oversized vault entry".to_owned()),
            workspace_root: PathBuf::from("/tmp/ws-giant"),
        };
        let err = save_adopted_persona_in(vault_tmp.path(), &export)
            .expect_err("entry > 1 MiB must be rejected before write");
        assert!(
            err.to_string().contains("exceeds maximum allowed size"),
            "unexpected error: {err}"
        );
        assert!(
            !vault_tmp.path().join("giant.json").exists(),
            "oversized entry must not be written to disk"
        );
    }
}
