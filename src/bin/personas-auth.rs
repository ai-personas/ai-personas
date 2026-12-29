//! Explicit host-side SIWC sign-in, refresh, and account status helper.
//!
//! Authentication runs outside generation and establishes an account grant only,
//! never model capability. Capability evidence digests are operator pins, not
//! proof of actual model capability.
//! After renewal, regenerate settings with `personas-provider` and apply them
//! explicitly via `ai-personas neural connect-provider-config --provider-config <FILE>`,
//! or use `ai-personas neural connect-codex`/`connect-platform`/`connect-openrouter`/`connect-anthropic`/`connect-gemini`/`connect-remote`/`connect-local-llm`/`connect-colab`/`connect-acp`
//! or `ai-personas neural configure` when saved expiry, model, or account
//! bindings differ. The runtime independently checks its saved pins.

use ai_personas::auth::{
    AuthError, AuthFlow, Clock, CredentialRecord, Entropy, IdTokenVerifier, LockedVault, OsEntropy,
    PendingAuthorization, SystemClock, TokenRequest, TokenResponse, TokenTransport, Vault,
};
use clap::{error::ErrorKind, Parser, Subcommand};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use url::Url;

type Result<T> = std::result::Result<T, AuthError>;
const ISSUER: &str = "https://auth.openai.com";
const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
const TOKEN_ENDPOINT: &str = "https://auth.openai.com/api/accounts/oauth/token";
const MAX_HTTP_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_CALLBACK_HEADER_BYTES: usize = 16 * 1024;
const MAX_CALLBACK_CONCURRENT_CONNECTIONS: usize = 16;
const MAX_CALLBACK_TOTAL_CONNECTIONS: usize = 256;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(10);
const CALLBACK_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIGURATION_NOTICE: &str = "Refresh does not update saved runtime configuration. Re-generate settings with `personas-provider` and apply them via `ai-personas neural connect-provider-config --provider-config <FILE>`, or use `ai-personas neural connect-codex`/`connect-platform`/`connect-openrouter`/`connect-anthropic`/`connect-gemini`/`connect-remote`/`connect-local-llm`/`connect-colab`/`connect-acp` or `ai-personas neural configure` when saved expiry, model, or account bindings differ.";

#[derive(Parser)]
#[command(
    name = "personas-auth",
    version,
    about = "Explicit host-side Personas SIWC sign-in, refresh, and status",
    after_help = "Select an explicit --vault path. Relative paths and existing aliases resolve to the same account location and lock. No credential discovery occurs. Open the authorization URL in a browser on the same host as this helper. Authentication establishes a grant, not model capability; no inference is performed by sign-in, refresh, or status. Capability digests are structural checks, not proof of actual capability. Refresh does not modify saved workspace configuration; re-generate settings with `personas-provider` and apply them via `ai-personas neural connect-provider-config --provider-config <FILE>`, or use `ai-personas neural connect-codex`/`connect-platform`/`connect-openrouter`/`connect-anthropic`/`connect-gemini`/`connect-remote`/`connect-local-llm`/`connect-colab`/`connect-acp` or `ai-personas neural configure` when saved expiry, model, or account bindings differ."
)]
struct Cli {
    /// Selected credential file; relative paths and existing aliases are accepted.
    #[arg(long, global = true)]
    vault: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read selected-vault account metadata only. No authentication or network.
    Status,
    /// Start a selected browser sign-in. No inference.
    SignIn {
        /// Bind only 127.0.0.1; zero selects an available port.
        #[arg(long, default_value_t = 0)]
        callback_port: u16,
        /// Emit browser authorization events as JSON lines on stderr for desktop clients.
        #[arg(long)]
        json_events: bool,
    },
    /// Explicitly renew the selected grant; saved runtime configuration is unchanged.
    Refresh,
}

#[tokio::main]
async fn main() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = error.print();
                return;
            }
            // Clap diagnostics can echo supplied argument values. Keep failures static.
            eprintln!("{{\"status\":\"error\",\"error\":\"invalid arguments; see --help\",\"automatic_retry\":false}}");
            std::process::exit(2);
        }
    };
    match run(cli).await {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!(
                "{}",
                json!({
                    "status": "error",
                    "error": error_message(&error),
                    "code": error_code(&error),
                    "automatic_retry": false
                })
            );
            // Also terminates any blocking lock acquisition abandoned on cancellation.
            std::process::exit(1);
        }
    }
}

fn error_message(error: &AuthError) -> &'static str {
    match error {
        AuthError::Transport => "authorization transport failed",
        AuthError::Timeout => "operation deadline exceeded",
        AuthError::Protocol => "invalid or oversized authorization input",
        AuthError::Identity => "identity verification failed",
        AuthError::Scope => "required grant scope is unavailable",
        AuthError::Expired => "credential expired; explicit renewal is required",
        AuthError::Binding => "selected credential or configuration binding mismatch",
        AuthError::Vault => "selected vault or its transaction files are unavailable or invalid",
        AuthError::Busy => "selected vault is busy",
        AuthError::TooEarly => "credential renewal is too early",
        AuthError::CommitUncertain => "credential commit outcome is unknown; do not retry",
        AuthError::Entropy => "secure randomness is unavailable",
        AuthError::State => "authorization state validation failed",
        AuthError::Denied => "operation denied or canceled",
    }
}

fn error_code(error: &AuthError) -> &'static str {
    match error {
        AuthError::Vault => "native_vault_location_unsupported",
        AuthError::Busy => "vault_busy",
        AuthError::Expired => "credential_expired",
        AuthError::Binding => "credential_binding_mismatch",
        AuthError::Scope => "grant_scope_unavailable",
        AuthError::Denied => "authorization_denied",
        AuthError::CommitUncertain => "credential_commit_uncertain",
        AuthError::Transport => "authorization_transport_failed",
        AuthError::Timeout => "operation_timeout",
        AuthError::Protocol => "invalid_authorization_protocol",
        AuthError::Identity => "identity_verification_failed",
        AuthError::TooEarly => "credential_renewal_too_early",
        AuthError::Entropy => "secure_randomness_unavailable",
        AuthError::State => "authorization_state_invalid",
    }
}

async fn run(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::Status => {
            let vault = cli.vault.ok_or(AuthError::Vault)?;
            // A protected registration can exist without a credential file.
            // Read both completely under the selected vault lock.
            // Status neither creates a host identity nor constructs HTTP adapters.
            let guard = open_locked(&vault, false).await?;
            let record = guard.load()?;
            let registration_present = guard.pending_registration()?.is_some();
            match record {
                Some(record) => emit_record(&record)?,
                None => emit(json!({
                    "status": if registration_present {
                        "registration_pending"
                    } else {
                        "grant_unavailable"
                    },
                    "grant_connected": false,
                    "grant_record_present": false,
                    "registration_present": registration_present,
                    "account_verified": false,
                    "capability_verified": false,
                    "inference_performed": false
                }))?,
            }
        }
        Command::SignIn {
            callback_port,
            json_events,
        } => {
            let vault = cli.vault.ok_or(AuthError::Vault)?;
            cancellable(sign_in(&vault, callback_port, json_events)).await?;
        }
        Command::Refresh => {
            let vault = cli.vault.ok_or(AuthError::Vault)?;
            cancellable(refresh(&vault)).await?;
        }
    }
    Ok(0)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let (Ok(mut sigint), Ok(mut sigterm)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) {
            tokio::select! {
                _ = sigint.recv() => {},
                _ = sigterm.recv() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn cancellable<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::select! {
        biased;
        _ = shutdown_signal() => Err(AuthError::Denied),
        result = operation => result,
    }
}

async fn open_locked(path: &Path, create_parent: bool) -> Result<LockedVault> {
    let path = path.to_owned();
    let task = tokio::task::spawn_blocking(move || {
        let vault = if create_parent {
            Vault::open_for_sign_in(&path)?
        } else {
            Vault::open(&path)?
        };
        vault.lock()
    });
    task.await.map_err(|_| AuthError::Vault)?
}

struct SignInAttempt {
    host_id: String,
    pending: PendingAuthorization,
}

impl SignInAttempt {
    fn begin(
        guard: &LockedVault,
        redirect_uri: String,
        entropy: &mut dyn Entropy,
        clock: &dyn Clock,
    ) -> Result<Self> {
        let previous = guard.load()?;
        let registration = guard.pending_registration()?;
        // Persist or reuse the shared protected host identity before displaying
        // a URL, including when only a credential-free registration survives.
        let host_id = guard.host_id(entropy)?;
        if let Some(record) = previous.as_ref() {
            check_host(record, &host_id)?;
        }
        let flow = AuthFlow::new(host_id.clone(), redirect_uri)?;
        let pending = match (previous.as_ref(), registration.as_ref()) {
            // A receipt must never replace an existing account's identity pin.
            (Some(record), _) => flow.begin(entropy, clock, Some(record))?,
            (None, Some(registration)) => flow.begin_registered(entropy, clock, registration)?,
            (None, None) => flow.begin(entropy, clock, None)?,
        };
        Ok(Self { host_id, pending })
    }

    fn authorization_url(&self) -> &str {
        self.pending.authorization_url()
    }

    async fn complete(
        self,
        guard: &LockedVault,
        callback: &str,
        transport: &dyn TokenTransport,
        verifier: &IdTokenVerifier,
        clock: &dyn Clock,
    ) -> Result<CredentialRecord> {
        let registration = self
            .pending
            .validate_callback_registration(callback, clock)?;
        // This receipt contains no authorization secrets. Any retention error,
        // including uncertain durability, stops before constructing an exchange.
        guard.retain_pending_registration(&registration)?;
        let record = self
            .pending
            .exchange(callback, transport, verifier, clock)
            .await?;
        check_host(&record, &self.host_id)?;
        if record.expires_at_unix() <= clock.now_unix() {
            return Err(AuthError::Expired);
        }
        // Give cancellation priority before the synchronous atomic commit.
        // The vault cleans the matching receipt only after durable credentials.
        tokio::task::yield_now().await;
        guard.save(&record)?;
        Ok(record)
    }
}

async fn sign_in(path: &Path, port: u16, json_events: bool) -> Result<()> {
    let guard = open_locked(path, true).await?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| AuthError::Transport)?;
    let port = listener
        .local_addr()
        .map_err(|_| AuthError::Transport)?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
    let mut entropy = OsEntropy;
    let clock = SystemClock;
    let attempt = SignInAttempt::begin(&guard, redirect_uri, &mut entropy, &clock)?;
    let expected_state = extract_expected_state(attempt.authorization_url())?;
    let transport = HttpsTransport::new()?;
    // Only this library-generated authorization URL is displayed. Callback
    // queries, token requests, credentials, and transport errors are never logged.
    if json_events {
        eprintln!("{}", json!({"event":"authorization", "url":attempt.authorization_url(), "user_code":null}));
    } else {
        eprintln!("Open this new authorization URL in a browser on this same host:");
        eprintln!("{}", attempt.authorization_url());
    }
    let callback = receive_callback(listener, port, expected_state).await?;
    // Refresh JWKS after callback receipt instead of relying on a pre-login snapshot
    // that could become stale while the user completes interactive sign-in.
    let verifier = transport.verifier().await?;
    // receive_callback owns and closes the listener before this single exchange.
    // The selected vault lock remains held through receipt and credential commits.
    let record = attempt
        .complete(&guard, &callback, &transport, &verifier, &clock)
        .await?;
    emit_record(&record)
}

async fn refresh(path: &Path) -> Result<()> {
    let mut guard = open_locked(path, false).await?;
    let previous = guard.load()?.ok_or(AuthError::Vault)?;
    let host_id = guard.host_id(&mut OsEntropy)?;
    check_host(&previous, &host_id)?;
    let transport = HttpsTransport::new()?;
    let verifier = transport.verifier().await?;
    // The selected account lock remains held during validation, transport, and
    // the library's atomic credential replacement. No runtime state is opened.
    let record = guard.refresh(&transport, &verifier, &SystemClock).await?;
    emit_record(&record)
}

fn check_host(record: &CredentialRecord, host_id: &str) -> Result<()> {
    if record.metadata().ext_agent_host_id != host_id {
        return Err(AuthError::Binding);
    }
    Ok(())
}

fn account_digest(account: &str) -> String {
    hex::encode(Sha256::digest(account.as_bytes()))
}

fn emit_record(record: &CredentialRecord) -> Result<()> {
    emit(record_status(record, &SystemClock))
}

fn record_status(record: &CredentialRecord, clock: &dyn Clock) -> serde_json::Value {
    let metadata = record.metadata();
    // Handoff checks refresh fences and stale handles as well as expiry.
    let current = record.handoff(clock).is_ok();
    // Explicit allowlist: never serialize CredentialRecord or RuntimeHandoff.
    json!({
        "status": if current { "grant_connected" } else { "grant_unavailable" },
        "grant_connected": current,
        "grant_record_present": true,
        "capability_verified": false,
        "inference_performed": false,
        "expires_at_unix": record.expires_at_unix(),
        "account_sha256": account_digest(&record.account_binding()),
        "metadata": {
            "issuer": metadata.issuer,
            "subject": metadata.subject,
            "client_id": metadata.client_id,
            "ext_agent_host_id": metadata.ext_agent_host_id,
            "expires_at_unix": metadata.expires_at_unix,
            "scopes": metadata.scopes
        },
        "runtime_configuration_updated": false,
        "configuration_notice": CONFIGURATION_NOTICE
    })
}

fn emit(value: serde_json::Value) -> Result<()> {
    use std::io::Write;
    let encoded = serde_json::to_vec(&value).map_err(|_| AuthError::Protocol)?;
    let mut output = std::io::stdout().lock();
    output
        .write_all(&encoded)
        .map_err(|_| AuthError::Protocol)?;
    output.write_all(b"\n").map_err(|_| AuthError::Protocol)?;
    output.flush().map_err(|_| AuthError::Protocol)
}

struct HttpsTransport {
    client: reqwest::Client,
}

impl HttpsTransport {
    fn new() -> Result<Self> {
        let client = ai_personas::http_fetch::client_builder_with_env_tls(reqwest::Client::builder())
            .https_only(true)
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connection_verbose(false)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()
            .map_err(|_| AuthError::Transport)?;
        Ok(Self { client })
    }

    fn build_token_request(&self, request: TokenRequest) -> Result<reqwest::Request> {
        if request.endpoint != TOKEN_ENDPOINT {
            return Err(AuthError::Protocol);
        }
        self.client
            .post(TOKEN_ENDPOINT)
            .header("accept", "application/json")
            .header("accept-encoding", "identity")
            .form(&request.form)
            .build()
            .map_err(|_| AuthError::Transport)
    }

    async fn fetch(&self, request: reqwest::Request) -> Result<TokenResponse> {
        let response = self.client.execute(request).await.map_err(http_error)?;
        {
            let values = response
                .headers()
                .get_all(reqwest::header::CONTENT_ENCODING);
            let mut encodings = values.iter();
            if encodings
                .next()
                .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
                || encodings.next().is_some()
            {
                return Err(AuthError::Protocol);
            }
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_HTTP_RESPONSE_BYTES as u64)
        {
            return Err(AuthError::Protocol);
        }
        let status = response.status().as_u16();
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        loop {
            tokio::task::yield_now().await;
            match stream.next().await {
                Some(chunk) => {
                    let chunk = chunk.map_err(http_error)?;
                    if body.len().saturating_add(chunk.len()) > MAX_HTTP_RESPONSE_BYTES {
                        return Err(AuthError::Protocol);
                    }
                    body.extend_from_slice(&chunk);
                }
                None => return Ok(TokenResponse { status, body }),
            }
        }
    }

    async fn get_document(&self, url: Url) -> Result<Vec<u8>> {
        let request = self
            .client
            .get(url)
            .header("accept", "application/json")
            .header("accept-encoding", "identity")
            .build()
            .map_err(|_| AuthError::Transport)?;
        let response = self.fetch(request).await?;
        if response.status != 200 {
            return Err(AuthError::Protocol);
        }
        Ok(response.body)
    }

    async fn verifier(&self) -> Result<IdTokenVerifier> {
        let discovery = Url::parse(DISCOVERY).map_err(|_| AuthError::Protocol)?;
        let configuration = self.get_document(discovery).await?;
        let jwks = self.get_document(jwks_url(&configuration)?).await?;
        IdTokenVerifier::from_jwks(&jwks)
    }
}

impl TokenTransport for HttpsTransport {
    fn send<'a>(
        &'a self,
        request: TokenRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TokenResponse>> + Send + 'a>> {
        Box::pin(async move {
            // Endpoint rejection precedes request execution or DNS resolution.
            let request = self.build_token_request(request)?;
            self.fetch(request).await
        })
    }
}

fn http_error(error: reqwest::Error) -> AuthError {
    if error.is_timeout() {
        AuthError::Timeout
    } else {
        AuthError::Transport
    }
}

fn jwks_url(configuration: &[u8]) -> Result<Url> {
    #[derive(Deserialize)]
    struct Configuration {
        issuer: String,
        jwks_uri: String,
    }
    let value = ai_personas::files::parse_json_unique(configuration)
        .map_err(|_| AuthError::Protocol)?;
    let document: Configuration = serde_json::from_value(value).map_err(|_| AuthError::Protocol)?;
    if document.issuer != ISSUER {
        return Err(AuthError::Identity);
    }
    let authority = document
        .jwks_uri
        .strip_prefix("https://")
        .ok_or(AuthError::Protocol)?
        .split(['/', '?', '#'])
        .next()
        .ok_or(AuthError::Protocol)?;
    if authority.contains('@') || document.jwks_uri.contains('\\') {
        return Err(AuthError::Protocol);
    }
    let url = Url::parse(&document.jwks_uri).map_err(|_| AuthError::Protocol)?;
    if url.scheme() != "https"
        || url.host_str() != Some("auth.openai.com")
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(AuthError::Protocol);
    }
    Ok(url)
}

fn valid_percent_encoding(bytes: &[u8]) -> bool {
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

fn constant_time_equal(expected: &[u8], actual: &[u8]) -> bool {
    let mut difference = expected.len() ^ actual.len();
    for (index, byte) in expected.iter().enumerate() {
        difference |= usize::from(*byte ^ actual.get(index).copied().unwrap_or(0));
        difference = std::hint::black_box(difference);
    }
    difference == 0
}

fn extract_expected_state(authorization_url: &str) -> Result<String> {
    let parsed = Url::parse(authorization_url).map_err(|_| AuthError::Protocol)?;
    parsed
        .query_pairs()
        .find_map(|(key, value)| (key == "state" && !value.is_empty()).then(|| value.into_owned()))
        .ok_or(AuthError::State)
}

fn split_crlf_lines(block: &[u8]) -> Result<Vec<&[u8]>> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < block.len() {
        if block[index] == b'\r' {
            if index + 1 >= block.len() || block[index + 1] != b'\n' {
                return Err(AuthError::Protocol);
            }
            lines.push(&block[start..index]);
            index += 2;
            start = index;
        } else if block[index] == b'\n' {
            return Err(AuthError::Protocol);
        } else {
            index += 1;
        }
    }
    lines.push(&block[start..]);
    Ok(lines)
}

fn parse_callback_request(bytes: &[u8], port: u16, expected_state: &str) -> Result<String> {
    if port == 0
        || expected_state.is_empty()
        || bytes.len() > MAX_CALLBACK_HEADER_BYTES
        || !bytes.ends_with(b"\r\n\r\n")
    {
        return Err(AuthError::Protocol);
    }
    let end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(AuthError::Protocol)?;
    if end + 4 != bytes.len() {
        return Err(AuthError::Protocol);
    }
    let lines = split_crlf_lines(&bytes[..end])?;
    let request_line_bytes = *lines.first().ok_or(AuthError::Protocol)?;
    if !request_line_bytes.is_ascii() {
        return Err(AuthError::Protocol);
    }
    let request_line = std::str::from_utf8(request_line_bytes).map_err(|_| AuthError::Protocol)?;
    let mut request = request_line.split(' ');
    if request.next() != Some("GET") {
        return Err(AuthError::Protocol);
    }
    let target = request.next().ok_or(AuthError::Protocol)?;
    if request.next() != Some("HTTP/1.1")
        || request.next().is_some()
        || target.bytes().any(|byte| !byte.is_ascii_graphic())
        || target.contains('#')
    {
        return Err(AuthError::Protocol);
    }
    let (path, query) = target.split_once('?').ok_or(AuthError::Protocol)?;
    if path != "/auth/callback" || query.is_empty() || !valid_percent_encoding(query.as_bytes()) {
        return Err(AuthError::Protocol);
    }
    let mut host: Option<&str> = None;
    for &line in &lines[1..] {
        let colon = line
            .iter()
            .position(|&byte| byte == b':')
            .ok_or(AuthError::Protocol)?;
        let name_bytes = &line[..colon];
        let value_bytes = &line[colon + 1..];
        if name_bytes.is_empty()
            || !name_bytes
                .iter()
                .all(|&byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
            || value_bytes
                .iter()
                .any(|&byte| (byte < b' ' && byte != b'\t') || byte == 0x7f)
        {
            return Err(AuthError::Protocol);
        }
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| AuthError::Protocol)?
            .to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "content-length" | "transfer-encoding" | "expect"
        ) {
            return Err(AuthError::Protocol);
        }
        if name == "host" {
            if host.is_some() || !value_bytes.is_ascii() {
                return Err(AuthError::Protocol);
            }
            let value = std::str::from_utf8(value_bytes).map_err(|_| AuthError::Protocol)?;
            host = Some(value.trim_matches([' ', '\t']));
        }
    }
    let expected_host = format!("127.0.0.1:{port}");
    if host != Some(expected_host.as_str()) {
        return Err(AuthError::Protocol);
    }
    let exact_url = format!("http://{expected_host}{target}");
    let parsed = Url::parse(&exact_url).map_err(|_| AuthError::Protocol)?;
    let mut query_names = BTreeSet::new();
    let mut actual_state: Option<String> = None;
    for (key, value) in parsed.query_pairs() {
        if key.is_empty()
            || key.chars().chain(value.chars()).any(char::is_control)
            || !query_names.insert(key.clone().into_owned())
        {
            return Err(AuthError::Protocol);
        }
        if key == "state" {
            actual_state = Some(value.into_owned());
        }
    }
    let Some(actual_state) = actual_state else {
        return Err(AuthError::State);
    };
    if !constant_time_equal(expected_state.as_bytes(), actual_state.as_bytes()) {
        return Err(AuthError::State);
    }
    // Keep the exact supplied query. The library verifies state, code, client,
    // and all remaining callback semantics before any token transport call.
    Ok(exact_url)
}

async fn read_callback(stream: &mut TcpStream, port: u16, expected_state: &str) -> Result<String> {
    tokio::time::timeout(CALLBACK_READ_TIMEOUT, async {
        let mut bytes = Vec::with_capacity(1024);
        let mut buffer = [0u8; 1024];
        loop {
            let count = stream
                .read(&mut buffer)
                .await
                .map_err(|_| AuthError::Protocol)?;
            if count == 0 {
                return Err(AuthError::Protocol);
            }
            let prev_len = bytes.len();
            if prev_len.saturating_add(count) > MAX_CALLBACK_HEADER_BYTES {
                return Err(AuthError::Protocol);
            }
            bytes.extend_from_slice(&buffer[..count]);
            let scan_start = prev_len.saturating_sub(3);
            if bytes[scan_start..]
                .windows(4)
                .any(|window| window == b"\r\n\r\n")
            {
                return parse_callback_request(&bytes, port, expected_state);
            }
        }
    })
    .await
    .map_err(|_| AuthError::Timeout)?
}

async fn callback_response(stream: &mut TcpStream, accepted: bool) {
    let (status, body) = if accepted {
        (
            "200 OK",
            "Callback received. Return to the Personas helper.\n",
        )
    } else {
        (
            "400 Bad Request",
            "Callback rejected. Return to the Personas helper.\n",
        )
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tokio::time::timeout(CALLBACK_WRITE_TIMEOUT, async {
        if stream.write_all(response.as_bytes()).await.is_ok() {
            let _ = stream.shutdown().await;
        }
    })
    .await;
}

async fn receive_callback(
    listener: TcpListener,
    port: u16,
    expected_state: String,
) -> Result<String> {
    receive_callback_with_limits(
        listener,
        port,
        expected_state,
        MAX_CALLBACK_CONCURRENT_CONNECTIONS,
        MAX_CALLBACK_TOTAL_CONNECTIONS,
    )
    .await
}

async fn receive_callback_with_limits(
    listener: TcpListener,
    port: u16,
    expected_state: String,
    max_concurrent: usize,
    max_total: usize,
) -> Result<String> {
    // Independent connections remain serviceable while an earlier browser
    // connection is idle, while bounding concurrency, total accepted attempts,
    // and per-connection read/write timeouts.
    let max_concurrent = max_concurrent.max(1);
    let expected_state: Arc<str> = Arc::from(expected_state);
    let mut connections = tokio::task::JoinSet::new();
    let mut accepted_total: usize = 0;
    loop {
        if accepted_total >= max_total && connections.is_empty() {
            return Err(AuthError::Protocol);
        }
        tokio::select! {
            incoming = listener.accept(), if connections.len() < max_concurrent && accepted_total < max_total => {
                let (mut stream, peer) = incoming.map_err(|_| AuthError::Transport)?;
                if peer.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
                    continue;
                }
                accepted_total += 1;
                let state = Arc::clone(&expected_state);
                connections.spawn(async move {
                    let parsed = read_callback(&mut stream, port, &state).await;
                    callback_response(&mut stream, parsed.is_ok()).await;
                    parsed
                });
            }
            completed = connections.join_next(), if !connections.is_empty() => {
                if let Some(Ok(Ok(callback))) = completed {
                    return Ok(callback);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_callback_rejects_favicon_and_wrong_state_and_accepts_matching_state() {
        let port = 43210;
        let expected_state = "expected-state-token-123";

        let favicon = format!("GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        assert_eq!(
            parse_callback_request(favicon.as_bytes(), port, expected_state).err(),
            Some(AuthError::Protocol)
        );

        let missing_state =
            format!("GET /auth/callback?code=abc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        assert_eq!(
            parse_callback_request(missing_state.as_bytes(), port, expected_state).err(),
            Some(AuthError::State)
        );

        let wrong_state = format!(
            "GET /auth/callback?state=other&code=abc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        );
        assert_eq!(
            parse_callback_request(wrong_state.as_bytes(), port, expected_state).err(),
            Some(AuthError::State)
        );

        // Matching state with duplicate benign headers and UTF-8 Referer succeeds.
        let valid = format!(
            "GET /auth/callback?state={expected_state}&code=xyz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/html\r\nAccept: */*\r\nReferer: https://example.com/caf\u{00e9}\r\n\r\n"
        );
        let parsed = parse_callback_request(valid.as_bytes(), port, expected_state)
            .expect("valid callback");
        assert_eq!(
            parsed,
            format!("http://127.0.0.1:{port}/auth/callback?state={expected_state}&code=xyz")
        );

        // Duplicate Host header is still rejected.
        let dup_host = format!(
            "GET /auth/callback?state={expected_state}&code=xyz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        );
        assert_eq!(
            parse_callback_request(dup_host.as_bytes(), port, expected_state).err(),
            Some(AuthError::Protocol)
        );
    }

    #[tokio::test]
    async fn receive_callback_ignores_favicon_and_wrong_state_until_matching_state_arrives() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        let expected_state = "state-ok-98765".to_owned();

        let server = tokio::spawn(receive_callback_with_limits(
            listener,
            port,
            expected_state.clone(),
            4,
            8,
        ));

        async fn send_raw(port: u16, req: &str) -> String {
            let mut s = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .expect("connect");
            s.write_all(req.as_bytes()).await.expect("write");
            let mut resp = Vec::new();
            let _ = s.read_to_end(&mut resp).await;
            String::from_utf8_lossy(&resp).into_owned()
        }

        // 1. Browser /favicon.ico probe -> 400, listener stays alive.
        let r1 = send_raw(
            port,
            &format!("GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        )
        .await;
        assert!(r1.starts_with("HTTP/1.1 400 Bad Request"));

        // 2. Rogue hit on /auth/callback with wrong state -> 400, listener stays alive.
        let r2 = send_raw(
            port,
            &format!(
                "GET /auth/callback?state=wrong&code=hijack HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
            ),
        )
        .await;
        assert!(r2.starts_with("HTTP/1.1 400 Bad Request"));

        // 3. Real callback with matching state -> 200, listener completes.
        let r3 = send_raw(
            port,
            &format!(
                "GET /auth/callback?state={expected_state}&code=real-code HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
            ),
        )
        .await;
        assert!(r3.starts_with("HTTP/1.1 200 OK"));

        let callback = server.await.expect("join").expect("callback accepted");
        assert!(callback.contains("code=real-code"));
    }

    #[tokio::test]
    async fn receive_callback_enforces_max_total_connection_bound() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();

        let server = tokio::spawn(receive_callback_with_limits(
            listener,
            port,
            "expected-only".to_owned(),
            2,
            2,
        ));

        for _ in 0..2 {
            let mut s = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .expect("connect");
            let req = format!("GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
            s.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf).await;
        }

        let res = server.await.expect("join");
        assert_eq!(res.err(), Some(AuthError::Protocol));
    }
}
