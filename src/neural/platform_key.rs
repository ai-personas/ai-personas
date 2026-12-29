//! An operator-selected private API key file (OpenAI, OpenRouter, Anthropic, Gemini, or Remote Endpoint).
//! Secrets never enter the SQLite store, the workspace environment, or persona requests.
use super::{failure, Result};

pub(super) const DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS: u64 = 8192;
const MAX_KEY_FILE_BYTES: u64 = 64 * 1024;
use crate::provider::{
    self, AccessMode, CredentialReference, CredentialSource, Failure, Secret, SecretReference,
};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

fn mode_constants(mode: AccessMode) -> Result<(&'static str, &'static str, &'static str, &'static str, &'static str)> {
    match mode {
        AccessMode::PlatformApiKey => Ok((
            "PERSONAS_OPENAI_API_KEY",
            "PERSONAS_OPENAI_BINDING",
            "open_ai",
            "studio-openai-key",
            "OpenAI",
        )),
        AccessMode::OpenRouterApiKey => Ok((
            "PERSONAS_OPENROUTER_API_KEY",
            "PERSONAS_OPENROUTER_BINDING",
            "open_router",
            "studio-openrouter-key",
            "OpenRouter",
        )),
        AccessMode::AnthropicApiKey => Ok((
            "PERSONAS_ANTHROPIC_API_KEY",
            "PERSONAS_ANTHROPIC_BINDING",
            "anthropic",
            "studio-anthropic-key",
            "Anthropic",
        )),
        AccessMode::GeminiApiKey => Ok((
            "PERSONAS_GEMINI_API_KEY",
            "PERSONAS_GEMINI_BINDING",
            "gemini",
            "studio-gemini-key",
            "Gemini",
        )),
        AccessMode::RemoteEndpoint => Ok((
            "PERSONAS_REMOTE_ENDPOINT_API_KEY",
            "PERSONAS_REMOTE_ENDPOINT_BINDING",
            "remote_endpoint",
            "studio-remote-endpoint-key",
            "Remote endpoint",
        )),
        _ => Err(failure("Unsupported API key provider mode")),
    }
}

pub(super) fn canonical(path: &Path, working_directory: &Path) -> Result<PathBuf> {
    let path = crate::platform::canonicalize(path)?;
    if path.starts_with(crate::platform::canonicalize(working_directory)?) {
        return Err(failure("Keep the private key file outside the shared working directory"));
    }
    Ok(path)
}

fn reject_inside_working_directory(path: &Path, working_directory: &Path) -> Result<()> {
    let wd_canon = crate::platform::canonicalize(working_directory)?;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    for ancestor in abs.ancestors() {
        if ancestor.exists() {
            let anc_canon = crate::platform::canonicalize(ancestor)?;
            if anc_canon.starts_with(&wd_canon) {
                return Err(failure(
                    "Keep the private key file outside the shared working directory",
                ));
            }
            break;
        }
    }
    Ok(())
}

/// Write a single API key atomically to a private file with 0600 permissions
/// (creating parent directories with 0700 if needed).
pub fn save_private_key(path: &Path, key: &str) -> Result<PathBuf> {
    save_private_key_outside(path, key, None)
}

/// Write a single API key atomically to a private file with 0600 permissions,
/// rejecting any path inside `working_directory` when provided.
pub fn save_private_key_outside(
    path: &Path,
    key: &str,
    working_directory: Option<&Path>,
) -> Result<PathBuf> {
    let key = key.trim();
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(failure("Enter a nonempty API key without spaces"));
    }
    if key.len() as u64 > MAX_KEY_FILE_BYTES {
        return Err(failure(format!(
            "API key exceeds maximum allowed size ({} > {} bytes)",
            key.len(),
            MAX_KEY_FILE_BYTES
        )));
    }
    let file_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| failure("Choose a valid path for the private key file"))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => return Err(failure("Choose a valid path for the private key file")),
    };
    if let Some(wd) = working_directory {
        reject_inside_working_directory(path, wd)?;
    }
    crate::platform::create_private_dir_all(parent)?;
    let parent_canon = crate::platform::canonicalize(parent)?;
    if let Some(wd) = working_directory {
        let wd_canon = crate::platform::canonicalize(wd)?;
        if parent_canon.starts_with(&wd_canon) {
            return Err(failure(
                "Keep the private key file outside the shared working directory",
            ));
        }
    }
    let target = parent_canon.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if crate::platform::is_reparse_or_symlink(&meta) || meta.is_dir() {
            return Err(failure("Choose a regular private key file path"));
        }
    }
    let mut temp = tempfile::NamedTempFile::new_in(&parent_canon)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    temp.write_all(key.as_bytes())?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(&target).map_err(|e| e.error)?;
    Ok(crate::platform::canonicalize(&target)?)
}

pub(super) struct FileSource {
    pub path: PathBuf,
    pub mode: AccessMode,
}

impl FileSource {
    pub fn for_mode(path: PathBuf, mode: AccessMode) -> Self {
        Self { path, mode }
    }

    fn key(&self) -> Result<String> {
        let (_, _, json_field, _, label) = mode_constants(self.mode)?;
        #[cfg(not(unix))]
        {
            let link_meta = std::fs::symlink_metadata(&self.path)?;
            if crate::platform::is_reparse_or_symlink(&link_meta) || !link_meta.is_file() {
                return Err(failure("Choose a regular private key file"));
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(&self.path)?;
        let meta = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let euid = unsafe { libc::geteuid() };
            let owner_private = meta.uid() == euid && (meta.mode() & 0o077 == 0);
            let container_ro_secret = (meta.uid() == 0 || meta.uid() == euid)
                && (meta.mode() & 0o222 == 0);
            if !meta.is_file() || (!owner_private && !container_ro_secret) {
                return Err(failure(
                    "Choose a private key file owned by your account (permissions 0600) or a read-only container secret mount",
                ));
            }
        }
        #[cfg(not(unix))]
        if !meta.is_file() {
            return Err(failure("Choose a regular private key file"));
        }
        if meta.len() > MAX_KEY_FILE_BYTES {
            return Err(failure(format!(
                "Private {label} key file exceeds maximum allowed size ({} > {} bytes)",
                meta.len(),
                MAX_KEY_FILE_BYTES
            )));
        }
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        file.take(MAX_KEY_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
            return Err(failure(format!(
                "Private {label} key file exceeds maximum allowed size ({MAX_KEY_FILE_BYTES} bytes)"
            )));
        }
        let raw =
            String::from_utf8(bytes).map_err(|_| failure(format!("Invalid {label} key file")))?;
        let value = raw.trim();
        let key = if value.starts_with('{') {
            let data: serde_json::Value =
                serde_json::from_str(value).map_err(|_| failure("Invalid private key file"))?;
            data["keys"][json_field]
                .as_str()
                .ok_or_else(|| failure(format!("No {label} key in this credential file")))?
                .to_owned()
        } else {
            value.to_owned()
        };
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(failure(format!("Invalid {label} key file")));
        }
        Ok(key)
    }
}

pub fn read_key_for_mode(mode: AccessMode, path: &Path) -> Result<String> {
    FileSource::for_mode(path.into(), mode).key()
}

pub fn read_key_file_for_mode(mode: AccessMode, path: &Path) -> Result<String> {
    read_key_for_mode(mode, path)
}

fn binding(prefix: &str, key: &str) -> String {
    format!("{prefix}:{}", crate::store::sha256_bytes(key.as_bytes()))
}

impl CredentialSource for FileSource {
    fn load(
        &self,
        reference: &CredentialReference,
        evidence_account: &SecretReference,
    ) -> std::result::Result<provider::CredentialBundle, Failure> {
        let (key_name, binding_name, _, prefix, _) =
            mode_constants(self.mode).map_err(|_| Failure::Configuration)?;
        match reference {
            CredentialReference::ApiKey {
                key_env,
                account_env,
            } if key_env.env == key_name
                && account_env.env == binding_name
                && evidence_account.env == binding_name => {}
            _ => return Err(Failure::Configuration),
        }
        let key = self.key().map_err(|_| Failure::CredentialMissing)?;
        let account = binding(prefix, &key);
        Ok(provider::CredentialBundle {
            credential: provider::Credential::ApiKey {
                key: Secret::new(key),
                account: Secret::new(account.clone()),
            },
            evidence_account: Secret::new(account),
        })
    }
}

pub(super) fn settings_for_mode(
    mode: AccessMode,
    path: &Path,
    model: &str,
    effort: &str,
) -> Result<provider::DirectSettings> {
    if mode == AccessMode::RemoteEndpoint {
        return Err(failure(
            "Remote endpoint key file settings require an explicit endpoint URL",
        ));
    }
    let (key_name, binding_name, _, prefix, _) = mode_constants(mode)?;
    let key = FileSource::for_mode(path.into(), mode).key()?;
    let account = SecretReference {
        env: binding_name.into(),
    };
    let settings = provider::DirectSettings {
        max_output_tokens: (mode == AccessMode::AnthropicApiKey)
            .then_some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS),
        endpoint_url: None,
        custom_headers: Default::default(),
        acp_agent: None,
        mode,
        model: model.into(),
        effort: effort.into(),
        credentials: CredentialReference::ApiKey {
            key_env: SecretReference {
                env: key_name.into(),
            },
            account_env: account.clone(),
        },
        evidence: provider::CapabilityEvidence {
            mode,
            model: model.into(),
            efforts: Default::default(),
            account_env: provider::AccountBindingReference::Environment(account),
            account_sha256: crate::store::sha256_bytes(binding(prefix, &key).as_bytes()),
            transport_profile: mode.profile().into(),
            catalog_evidence_sha256: None,
            structured_output_evidence_sha256: None,
        },
    };
    settings.validate()?;
    Ok(settings)
}

pub(super) fn settings_for_remote_endpoint(
    endpoint_base: &str,
    path: &Path,
    model: &str,
    effort: &str,
    custom_headers: std::collections::BTreeMap<String, String>,
) -> Result<provider::DirectSettings> {
    let normalized_base =
        crate::provider::capability_probe::normalize_remote_endpoint_base(endpoint_base)
            .map_err(failure)?;
    let (key_name, binding_name, _, prefix, _) = mode_constants(AccessMode::RemoteEndpoint)?;
    let key = FileSource::for_mode(path.into(), AccessMode::RemoteEndpoint).key()?;
    let account = SecretReference {
        env: binding_name.into(),
    };
    let trimmed_model = model.trim();
    let trimmed_effort = effort.trim();
    let effective_effort = if trimmed_effort.is_empty() {
        "default"
    } else {
        trimmed_effort
    };
    let settings = provider::DirectSettings {
        max_output_tokens: None,
        endpoint_url: Some(normalized_base),
        custom_headers,
        acp_agent: None,
        mode: AccessMode::RemoteEndpoint,
        model: trimmed_model.into(),
        effort: effective_effort.into(),
        credentials: CredentialReference::ApiKey {
            key_env: SecretReference {
                env: key_name.into(),
            },
            account_env: account.clone(),
        },
        evidence: provider::CapabilityEvidence {
            mode: AccessMode::RemoteEndpoint,
            model: trimmed_model.into(),
            efforts: Default::default(),
            account_env: provider::AccountBindingReference::Environment(account),
            account_sha256: crate::store::sha256_bytes(binding(prefix, &key).as_bytes()),
            transport_profile: AccessMode::RemoteEndpoint.profile().into(),
            catalog_evidence_sha256: None,
            structured_output_evidence_sha256: None,
        },
    };
    settings.validate()?;
    Ok(settings)
}

pub(super) fn settings(path: &Path, model: &str, effort: &str) -> Result<provider::DirectSettings> {
    settings_for_mode(AccessMode::PlatformApiKey, path, model, effort)
}

pub(crate) fn uses_key_file_binding(settings: &provider::DirectSettings) -> bool {
    let Ok((key_name, _, _, _, _)) = mode_constants(settings.mode) else {
        return false;
    };
    matches!(
        &settings.credentials,
        CredentialReference::ApiKey { key_env, .. } if key_env.env == key_name
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_keys_and_key_files_exceeding_64_kib() {
        let dir = tempfile::tempdir().expect("tempdir");
        let oversized_key = "k".repeat((MAX_KEY_FILE_BYTES as usize) + 1);
        let save_path = dir.path().join("too-big-save.key");
        let save_err = save_private_key(&save_path, &oversized_key)
            .expect_err("save_private_key must reject keys > 64 KiB");
        assert!(
            save_err.to_string().contains("exceeds maximum allowed size"),
            "unexpected save error: {save_err}"
        );
        assert!(!save_path.exists());

        let read_path = dir.path().join("too-big-read.key");
        std::fs::write(&read_path, &oversized_key).expect("write oversized key file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&read_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600");
        }
        let read_err = read_key_for_mode(AccessMode::PlatformApiKey, &read_path)
            .expect_err("read_key_for_mode must reject key files > 64 KiB instead of truncating");
        assert!(
            read_err.to_string().contains("exceeds maximum allowed size"),
            "unexpected read error: {read_err}"
        );

        // Exact 64 KiB key succeeds cleanly.
        let exact_key = "a".repeat(MAX_KEY_FILE_BYTES as usize);
        let exact_path = dir.path().join("exact-64k.key");
        std::fs::write(&exact_path, &exact_key).expect("write exact 64 KiB key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exact_path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600");
        }
        let loaded = read_key_for_mode(AccessMode::PlatformApiKey, &exact_path)
            .expect("exact 64 KiB key should load");
        assert_eq!(loaded.len(), MAX_KEY_FILE_BYTES as usize);
    }
}
