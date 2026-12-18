//! Filtered child command environment snapshot and deterministic environment digest.
use crate::secret_hygiene::{env_value_contains_secret, is_secret_env_key};
use crate::store::sha256_bytes;
use std::ffi::OsString;

/// Snapshot the filtered environment once so the receipt describes the exact command input.
/// Strips secret/credential environment keys as well as any variable (including proxy URLs)
/// whose value embeds userinfo or a high-confidence secret token.
pub(crate) fn command_environment() -> Vec<(OsString, OsString)> {
    let mut environment: Vec<_> = std::env::vars_os()
        .filter(|(name, value)| {
            let key = name.to_string_lossy();
            if is_secret_env_key(&key) {
                return false;
            }
            let val = value.to_string_lossy();
            !env_value_contains_secret(&key, &val)
        })
        .collect();
    environment.sort();
    environment
}

pub(crate) fn environment_sha256(environment: &[(OsString, OsString)]) -> String {
    let mut environment_bytes = Vec::new();
    for (key, value) in environment {
        for part in [key, value] {
            let bytes = crate::platform::os_str_bytes(part.as_os_str());
            environment_bytes.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            environment_bytes.extend_from_slice(&bytes);
        }
    }
    sha256_bytes(&environment_bytes)
}
