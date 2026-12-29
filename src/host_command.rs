//! Filtered child command environment snapshot and deterministic environment digest.
use crate::secret_hygiene::{env_value_contains_secret, is_secret_env_key};
use sha2::{Digest, Sha256};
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
    let mut hasher = Sha256::new();
    for (key, value) in environment {
        for part in [key, value] {
            let bytes = crate::platform::os_str_bytes(part.as_os_str());
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        }
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_buffered_sha256(environment: &[(OsString, OsString)]) -> String {
        let mut environment_bytes = Vec::new();
        for (key, value) in environment {
            for part in [key, value] {
                let bytes = crate::platform::os_str_bytes(part.as_os_str());
                environment_bytes.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                environment_bytes.extend_from_slice(&bytes);
            }
        }
        crate::store::sha256_bytes(&environment_bytes)
    }

    #[test]
    fn environment_sha256_streaming_matches_buffered_reference() {
        let cases: &[&[(&str, &str)]] = &[
            &[],
            &[("PATH", "/usr/bin:/bin")],
            &[
                ("HOME", "/home/dev"),
                ("LANG", "C.UTF-8"),
                ("UNICODE", "café-日本語"),
            ],
        ];
        for case in cases {
            let env: Vec<(OsString, OsString)> = case
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .collect();
            assert_eq!(environment_sha256(&env), reference_buffered_sha256(&env));
        }

        // Verify length-prefixed framing prevents concatenation collisions.
        let a = vec![(OsString::from("ab"), OsString::from("c"))];
        let b = vec![(OsString::from("a"), OsString::from("bc"))];
        assert_ne!(environment_sha256(&a), environment_sha256(&b));
    }
}
