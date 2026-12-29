//! Adapter from the selected Codex auth-status source to native ChatGPT OAuth.
//! Each load acquires credentials once and binds account and expiry to the same
//! returned bearer. Parsing imposes no application token or account byte quota.
//! Decoded claims provide consistency checks; trust comes from the selected source.
use crate::provider as p;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::Deserialize;
use sha2::{Digest, Sha256};


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexAuthMethod { Chatgpt, Unsupported }

/// Typed subset of getAuthStatus. Only exact upstream `chatgpt` maps to Chatgpt.
pub(crate) struct AuthStatusSnapshot {
    pub(crate) auth_method: Option<CodexAuthMethod>,
    pub(crate) auth_token: Option<String>,
}

/// One acquisition from the explicitly selected credential source. Implementations
/// retain process ownership until the actual result and cleanup are observed.
pub(crate) trait AuthorizedAuthStatusSource: Send + Sync {
    fn acquire(&self) -> Result<AuthStatusSnapshot, p::Failure>;
}

pub(super) fn parse_json(bytes: &[u8]) -> Result<serde_json::Value, p::Failure> {
    // Validate complete JSON and duplicate keys without parsing quotas.
    crate::files::parse_json_unique(bytes).map_err(|_| p::Failure::InvalidCredential)
}

struct CachedCodexBundle {
    fetched_at: std::time::Instant,
    token: p::Secret,
    account_id: p::Secret,
    expires_at_unix: u64,
}

pub(crate) struct CodexCredentialSource<S> {
    source: S,
    expected_account_sha256: String,
    cached: std::sync::Mutex<Option<CachedCodexBundle>>,
    refresh_lock: std::sync::Mutex<()>,
}

impl<S: AuthorizedAuthStatusSource> CodexCredentialSource<S> {
    pub(crate) fn new(source: S, expected_account_sha256: String) -> Result<Self, p::Failure> {
        if expected_account_sha256.len() != 64
            || !expected_account_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(p::Failure::Configuration);
        }
        Ok(Self {
            source,
            expected_account_sha256,
            cached: std::sync::Mutex::new(None),
            refresh_lock: std::sync::Mutex::new(()),
        })
    }
}

#[derive(Deserialize)]
struct AccessClaims {
    exp: Option<i64>,
    #[serde(rename = "https://api.openai.com/auth")]
    auth: Option<AccountClaims>,
}
#[derive(Deserialize)]
struct AccountClaims { chatgpt_account_id: Option<String> }

fn token_identity_and_expiry(token: &str) -> Result<(String, u64), p::Failure> {
    if token.is_empty()
        || !token.bytes().all(|b| b.is_ascii_graphic())
    { return Err(p::Failure::InvalidCredential); }
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else { return Err(p::Failure::InvalidCredential); };
    if header.is_empty() || payload.is_empty() || signature.is_empty() {
        return Err(p::Failure::InvalidCredential);
    }
    let payload = URL_SAFE_NO_PAD.decode(payload).map_err(|_| p::Failure::InvalidCredential)?;
    let claims: AccessClaims = serde_json::from_value(parse_json(&payload)?).map_err(|_| p::Failure::InvalidCredential)?;
    let expiry = claims.exp.and_then(|v| u64::try_from(v).ok()).filter(|v| *v > 0)
        .ok_or(p::Failure::InvalidCredential)?;
    let account = claims.auth.and_then(|a| a.chatgpt_account_id).ok_or(p::Failure::AccountMismatch)?;
    if account.is_empty()
        || !account.bytes().all(|b| b.is_ascii_graphic())
    { return Err(p::Failure::AccountMismatch); }
    Ok((account, expiry))
}

fn account_digest(account: &str) -> String { hex::encode(Sha256::digest(account.as_bytes())) }

/// Public picker metadata, with no bearer tokens or model calls.
#[derive(serde::Serialize)]
pub struct CodexModelCatalogue {
    pub models: Vec<super::codex_jsonrpc::CodexModelChoice>,
    pub inference_performed: bool,
    pub capability_verified: bool,
}

fn open_codex_factory<E>(
    executable: &std::path::Path,
    host_home: &std::path::Path,
    codex_home: &std::path::Path,
    create_codex_home: bool,
    cancellation: p::Cancellation,
    unavailable: E,
) -> Result<super::codex_jsonrpc::ProcessJsonRpcPeerFactory, E> {
    let build = || -> Option<super::codex_jsonrpc::ProcessJsonRpcPeerFactory> {
        let executable = std::fs::canonicalize(executable).ok()?;
        let host_home = std::fs::canonicalize(host_home).ok()?;
        // A first Codex sign-in may create its selected home; status never does.
        if create_codex_home {
            crate::platform::create_private_dir_all(codex_home).ok()?;
        }
        let codex_home = std::fs::canonicalize(codex_home).ok()?;
        if !executable.is_file() || !host_home.is_dir() || !codex_home.is_dir() {
            return None;
        }
        Some(
            super::codex_jsonrpc::ProcessJsonRpcPeerFactory::new(
                executable,
                vec!["app-server".into()],
                host_home,
                codex_home,
            )
            .with_cancellation(cancellation),
        )
    };
    build().ok_or(unavailable)
}

fn open_codex_rpc<E>(
    executable: &std::path::Path,
    host_home: &std::path::Path,
    codex_home: &std::path::Path,
    create_codex_home: bool,
    cancellation: p::Cancellation,
    unavailable: E,
) -> Result<
    super::codex_jsonrpc::AuthOnlyJsonRpc<super::codex_jsonrpc::ProcessJsonRpcPeerFactory>,
    E,
> {
    open_codex_factory(
        executable,
        host_home,
        codex_home,
        create_codex_home,
        cancellation,
        unavailable,
    )
    .map(super::codex_jsonrpc::AuthOnlyJsonRpc::new)
}

/// Graphical account status/sign-in. All output is a deliberate metadata
/// projection; bearer tokens never cross this helper boundary.
pub fn codex_account(
    executable: &std::path::Path, host_home: &std::path::Path, codex_home: &std::path::Path,
    login: Option<bool>, cancellation: p::Cancellation, event: impl FnMut(serde_json::Value),
) -> Result<serde_json::Value, super::onboarding::Code> {
    use super::onboarding::Code;
    let rpc = open_codex_rpc(
        executable,
        host_home,
        codex_home,
        login.is_some(),
        cancellation,
        Code::CredentialUnavailable,
    )?;
    match login {
        Some(device) => rpc.account_login(device, event),
        None => rpc.account_read(),
    }
    .map_err(|error| match error {
        super::codex_jsonrpc::RpcError::Cancelled => Code::Cancelled,
        _ => Code::CredentialUnavailable,
    })
}

/// Read-only live account metadata including one-way `account_sha256` digest so
/// multi-account telemetry can bind each live plan snapshot to its exact account
/// without ever exporting bearer tokens outside this trusted adapter.
pub fn codex_account_snapshot(
    executable: &std::path::Path,
    host_home: &std::path::Path,
    codex_home: &std::path::Path,
    cancellation: p::Cancellation,
) -> Result<serde_json::Value, super::onboarding::Code> {
    use super::codex_jsonrpc::{
        rpc_initialize, rpc_response, rpc_send, JsonRpcPeer, JsonRpcPeerFactory, RpcError,
    };
    use super::onboarding::Code;
    let map_error = |error| match error {
        RpcError::Cancelled => Code::Cancelled,
        _ => Code::CredentialUnavailable,
    };
    let factory = open_codex_factory(
        executable,
        host_home,
        codex_home,
        false,
        cancellation,
        Code::CredentialUnavailable,
    )?;
    let mut peer = factory.open().map_err(map_error)?;
    let result = (|| -> Result<serde_json::Value, RpcError> {
        rpc_initialize(&mut peer)?;
        rpc_send(
            &mut peer,
            serde_json::json!({"id": 2, "method": "account/read", "params": {"refreshToken": false}}),
        )?;
        let response = rpc_response(&mut peer, 2)?;
        let account = response.get("account").ok_or(RpcError::InvalidResponse)?;
        if !account.is_null() && !account.is_object() {
            return Err(RpcError::InvalidResponse);
        }
        let mut meta = serde_json::json!({
            "connected": account["type"] == "chatgpt",
            "kind": account["type"].as_str(),
            "email": account["email"].as_str(),
            "plan": account["planType"].as_str(),
            "inference_performed": false,
        });
        if meta["connected"].as_bool() == Some(true) {
            let status = (|| -> Result<(Option<String>, Option<String>), RpcError> {
                rpc_send(
                    &mut peer,
                    serde_json::json!({
                        "id": 3,
                        "method": "getAuthStatus",
                        "params": {"includeToken": true, "refreshToken": false}
                    }),
                )?;
                let result = rpc_response(&mut peer, 3)?;
                let object = result.as_object().ok_or(RpcError::InvalidResponse)?;
                let auth_method = match object.get("authMethod") {
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    None | Some(serde_json::Value::Null) => None,
                    _ => return Err(RpcError::InvalidResponse),
                };
                let auth_token = match object.get("authToken") {
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    None | Some(serde_json::Value::Null) => None,
                    _ => return Err(RpcError::InvalidResponse),
                };
                Ok((auth_method, auth_token))
            })();
            if let Ok((Some(method), Some(token))) = status {
                if method == "chatgpt" {
                    if let Ok((account_id, _expiry)) = token_identity_and_expiry(&token) {
                        meta["account_sha256"] =
                            serde_json::Value::String(account_digest(&account_id));
                    }
                }
            }
        }
        Ok(meta)
    })();
    peer.close().map_err(map_error)?;
    result.map_err(map_error)
}

/// Discover models and reasoning options through the selected Codex CLI.
/// This lists client metadata; it neither requests credentials nor starts inference.
pub fn catalogue_codex(
    executable: &std::path::Path,
    host_home: &std::path::Path,
    codex_home: &std::path::Path,
) -> Result<CodexModelCatalogue, super::onboarding::Code> {
    catalogue_codex_cancellable(executable, host_home, codex_home, p::Cancellation::default())
}

pub fn catalogue_codex_cancellable(
    executable: &std::path::Path,
    host_home: &std::path::Path,
    codex_home: &std::path::Path,
    cancellation: p::Cancellation,
) -> Result<CodexModelCatalogue, super::onboarding::Code> {
    use super::onboarding::Code;
    let models = open_codex_rpc(
        executable,
        host_home,
        codex_home,
        false,
        cancellation,
        Code::CatalogueUnavailable,
    )?
    .request_models()
    .map_err(|error| match error {
        super::codex_jsonrpc::RpcError::Cancelled => Code::Cancelled,
        _ => Code::CatalogueUnavailable,
    })?;
    Ok(CodexModelCatalogue { models, inference_performed: false, capability_verified: false })
}

/// Bind fresh settings to the selected Codex login without exporting credentials.
/// This performs authentication only; model capability remains unverified.
pub fn configure_codex(
    executable: &std::path::Path,
    host_home: &std::path::Path,
    codex_home: &std::path::Path,
    model: &str,
    effort: &str,
) -> Result<p::DirectSettings, p::ProviderError> {
    configure_codex_cancellable(
        executable,
        host_home,
        codex_home,
        model,
        effort,
        p::Cancellation::default(),
    )
}

pub fn configure_codex_cancellable(
    executable: &std::path::Path,
    host_home: &std::path::Path,
    codex_home: &std::path::Path,
    model: &str,
    effort: &str,
    cancellation: p::Cancellation,
) -> Result<p::DirectSettings, p::ProviderError> {
    use p::Clock;
    let configure = || -> Result<p::DirectSettings, p::Failure> {
        if [model, effort].iter().any(|value| value.is_empty()
            || value.chars().any(|c| c.is_whitespace() || c.is_control())) {
            return Err(p::Failure::Configuration);
        }
        let status = open_codex_rpc(
            executable,
            host_home,
            codex_home,
            false,
            cancellation,
            p::Failure::CredentialMissing,
        )?
        .acquire()?;
        if status.auth_method != Some(CodexAuthMethod::Chatgpt) {
            return Err(p::Failure::GrantMismatch);
        }
        let token = status.auth_token.ok_or(p::Failure::CredentialMissing)?;
        let (account, expiry) = token_identity_and_expiry(&token)?;
        if p::SystemClock.unix_seconds()? >= expiry {
            return Err(p::Failure::CredentialExpired);
        }
        Ok(p::DirectSettings {
            max_output_tokens: None,
            endpoint_url: None,
            custom_headers: Default::default(),
            acp_agent: None,
            mode: p::AccessMode::ChatgptOAuth,
            model: model.into(),
            effort: effort.into(),
            credentials: p::CredentialReference::EphemeralAuthOnly {
                grant: p::OAuthGrant::TraditionalChatgpt,
                expires_at_unix: expiry,
            },
            evidence: p::CapabilityEvidence {
                mode: p::AccessMode::ChatgptOAuth,
                model: model.into(),
                efforts: Default::default(),
                account_env: p::AccountBindingReference::EphemeralAuthOnly { ephemeral_auth_only: true },
                account_sha256: account_digest(&account),
                transport_profile: p::AccessMode::ChatgptOAuth.profile().into(),
                catalog_evidence_sha256: None,
                structured_output_evidence_sha256: None,
            },
        })
    };
    let settings = configure().map_err(p::ProviderError::Rejected)?;
    settings.validate()?;
    Ok(settings)
}

impl<S: AuthorizedAuthStatusSource> CodexCredentialSource<S> {
    fn try_cached_bundle(&self, now_unix: Option<u64>) -> Option<p::CredentialBundle> {
        let now_unix = now_unix?;
        let guard = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        let hit = guard.as_ref()?;
        if hit.fetched_at.elapsed() <= std::time::Duration::from_secs(45)
            && hit.expires_at_unix > now_unix.saturating_add(120)
        {
            let account = hit.account_id.clone();
            return Some(p::CredentialBundle {
                credential: p::Credential::OAuth {
                    grant: p::OAuthGrant::TraditionalChatgpt,
                    bearer: hit.token.clone(),
                    account: account.clone(),
                    expires_at_unix: hit.expires_at_unix,
                },
                evidence_account: account,
            });
        }
        None
    }

    fn acquire_bundle(&self) -> Result<p::CredentialBundle, p::Failure> {
        let current_now = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs())
        };
        if let Some(bundle) = self.try_cached_bundle(current_now()) {
            return Ok(bundle);
        }
        // Serialize refreshes so concurrent callers coalesce onto a single app-server
        // invocation and a slower earlier refresh can never overwrite a fresher token.
        let _refresh_guard = self.refresh_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bundle) = self.try_cached_bundle(current_now()) {
            return Ok(bundle);
        }

        let status = self.source.acquire()?;
        if status.auth_method != Some(CodexAuthMethod::Chatgpt) {
            return Err(p::Failure::GrantMismatch);
        }
        let token = status.auth_token.ok_or(p::Failure::CredentialMissing)?;
        let (account_id, expires_at_unix) = token_identity_and_expiry(&token)?;
        if account_digest(&account_id) != self.expected_account_sha256 {
            return Err(p::Failure::AccountMismatch);
        }
        let bearer = p::Secret::new(token);
        let account = p::Secret::new(account_id);
        {
            let now_unix = current_now().unwrap_or(0);
            let mut guard = self.cached.lock().unwrap_or_else(|e| e.into_inner());
            let should_replace = match guard.as_ref() {
                None => true,
                Some(existing) => {
                    existing.fetched_at.elapsed() > std::time::Duration::from_secs(45)
                        || existing.expires_at_unix <= now_unix.saturating_add(120)
                        || expires_at_unix >= existing.expires_at_unix
                }
            };
            if should_replace {
                *guard = Some(CachedCodexBundle {
                    fetched_at: std::time::Instant::now(),
                    token: bearer.clone(),
                    account_id: account.clone(),
                    expires_at_unix,
                });
            }
        }
        Ok(p::CredentialBundle {
            credential: p::Credential::OAuth {
                grant: p::OAuthGrant::TraditionalChatgpt,
                bearer,
                account: account.clone(),
                expires_at_unix,
            },
            evidence_account: account,
        })
    }
}

impl<S: AuthorizedAuthStatusSource> p::CredentialSource for CodexCredentialSource<S> {
    fn load(
        &self,
        reference: &p::CredentialReference,
        evidence_account: &p::SecretReference,
    ) -> Result<p::CredentialBundle, p::Failure> {
        let (token_env, account_env) = match reference {
            p::CredentialReference::OAuth {
                grant: p::OAuthGrant::TraditionalChatgpt,
                token_env,
                account_env,
                ..
            } => (token_env, account_env),
            _ => return Err(p::Failure::GrantMismatch),
        };

        // Preserve legacy behavior: the configured credential account reference
        // and evidence reference may use different names. Provider validation
        // compares actual account values and the saved account fingerprint.
        if token_env.env.is_empty()
            || account_env.env.is_empty()
            || evidence_account.env.is_empty()
        {
            return Err(p::Failure::Configuration);
        }
        self.acquire_bundle()
    }

    fn load_ephemeral(
        &self,
        reference: &p::CredentialReference,
        expected_account_sha256: &str,
    ) -> Result<p::CredentialBundle, p::Failure> {
        match reference {
            p::CredentialReference::EphemeralAuthOnly {
                grant: p::OAuthGrant::TraditionalChatgpt,
                expires_at_unix,
            } if *expires_at_unix > 0 => {}
            _ => return Err(p::Failure::GrantMismatch),
        }

        // This must be the fingerprint from saved CapabilityEvidence. Never
        // derive or update it from the newly acquired token.
        if expected_account_sha256 != self.expected_account_sha256 {
            return Err(p::Failure::AccountMismatch);
        }

        // Saved expiry is a snapshot. Return the fresh token's actual expiry;
        // DirectProvider enforces it against the injected clock before dispatch.
        self.acquire_bundle()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::CredentialSource;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn fake_jwt(account_id: &str, exp: u64) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload_json = serde_json::json!({
            "exp": exp,
            "https://api.openai.com/auth": { "chatgpt_account_id": account_id }
        })
        .to_string();
        let payload = URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
        format!("{header}.{payload}.sig")
    }

    struct SlowCountingSource {
        calls: AtomicUsize,
        token: String,
    }

    impl AuthorizedAuthStatusSource for SlowCountingSource {
        fn acquire(&self) -> Result<AuthStatusSnapshot, p::Failure> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            std::thread::sleep(std::time::Duration::from_millis(40));
            Ok(AuthStatusSnapshot {
                auth_method: Some(CodexAuthMethod::Chatgpt),
                auth_token: Some(self.token.clone()),
            })
        }
    }

    #[test]
    fn concurrent_refresh_is_serialized_singleflight() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(1_700_000_000);
        let exp = now.saturating_add(3600);
        let account = "acct-singleflight";
        let expected_sha = account_digest(account);
        let source = Arc::new(
            CodexCredentialSource::new(
                SlowCountingSource {
                    calls: AtomicUsize::new(0),
                    token: fake_jwt(account, exp),
                },
                expected_sha.clone(),
            )
            .expect("valid credential source"),
        );

        let reference = p::CredentialReference::EphemeralAuthOnly {
            grant: p::OAuthGrant::TraditionalChatgpt,
            expires_at_unix: exp,
        };
        let mut handles = Vec::new();
        for _ in 0..8 {
            let src = Arc::clone(&source);
            let ref_clone = reference.clone();
            let sha = expected_sha.clone();
            handles.push(std::thread::spawn(move || {
                src.load_ephemeral(&ref_clone, &sha)
            }));
        }
        for h in handles {
            let bundle = h.join().expect("thread joined").expect("bundle loaded");
            assert_eq!(bundle.evidence_account.expose(), account);
        }
        assert_eq!(source.source.calls.load(Ordering::Acquire), 1);
    }
}
