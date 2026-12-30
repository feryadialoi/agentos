//! MCP OAuth 2.1 client for remote Streamable HTTP servers (the
//! Claude-Code-authentication model): protected-resource metadata, the
//! authorization-server well-knowns, dynamic client registration,
//! authorization-code + PKCE, and a file-backed token cache with
//! refresh. Server config selects it with `auth: "oauth"`; the host
//! surfaces `POST .../login` (returns the authorize URL) and a public
//! `.../callback` route where the authorization server redirects back.
//!
//! Strictness carried from the reference host: credentials go only to
//! the configured token endpoint; login state is single-use; tokens
//! live in the local secrets domain (`.agentos/`, or the folder of the
//! user's configuration, see [`share_sign_ins`]), never in logs, errors,
//! or traces.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use serde::{Deserialize, Serialize};

use crate::McpError;

const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Static OAuth parameters derived from one server's config entry.
#[derive(Debug, Clone)]
pub struct OAuthParams {
    /// Config key of the server.
    pub server: String,
    /// Under which name the store has it.
    pub key: String,
    /// The Streamable HTTP resource endpoint being accessed.
    pub url: String,
    /// Absolute URL the authorization server redirects back to (the
    /// host's public callback route).
    pub redirect_uri: String,
    /// File-backed token cache location (`.agentos/mcp-auth.json`).
    pub store_path: PathBuf,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// PKCE verifier/challenge (RFC 7636, S256).
fn pkce_pair() -> Result<(String, String), McpError> {
    use base64::Engine as _;
    use rand::RngCore as _;
    use sha2::{Digest, Sha256};

    let mut random = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut random);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}

fn random_state() -> String {
    use base64::Engine as _;
    use rand::RngCore as _;
    let mut random = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut random);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random)
}

/// OAuth resource-server metadata (RFC 9728): which authorization
/// servers guard this resource.
#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    authorization_servers: Vec<String>,
}

/// Authorization-server metadata (RFC 8414 subset).
#[derive(Debug, Deserialize)]
struct AuthorizationServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    registration_endpoint: Option<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RegistrationResponse {
    client_id: String,
}

/// Token-endpoint response subset.
#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// Issued token set (persisted; secrets stay in the store file).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Millisecond epoch when `access_token` stops being valid.
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
    /// The registered client id used during the exchange.
    pub client_id: String,
    /// The server it was issued for: an entry that takes the name of another
    /// must not get its token. Absent in older stores.
    #[serde(default)]
    pub url: Option<String>,
}

/// A pending login awaiting the browser round trip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingLogin {
    /// Single-use CSRF check: the callback must echo this exactly.
    pub state: String,
    pub code_verifier: String,
    pub client_id: String,
}

/// File-backed store: pending logins and issued tokens per server.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    pending: std::collections::BTreeMap<String, PendingLogin>,
    #[serde(default)]
    tokens: std::collections::BTreeMap<String, TokenSet>,
}

impl Store {
    fn load(path: &Path) -> Store {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Atomic replace: live sessions re-read this file on every request,
    /// and a reader seeing a half-written store would read as signed out.
    fn save(&self, path: &Path) -> Result<(), McpError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| McpError::Protocol(e.to_string()))?;
        }
        let json =
            serde_json::to_vec_pretty(self).map_err(|e| McpError::Protocol(e.to_string()))?;
        use std::io::Write as _;
        let temp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
            .map_err(|e| McpError::Protocol(e.to_string()))?;
        // Local secrets domain: 0600 where the platform represents it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
        }
        file.write_all(&json)
            .map_err(|e| McpError::Protocol(e.to_string()))?;
        std::fs::rename(&temp, path).map_err(|e| McpError::Protocol(e.to_string()))
    }

    /// Load-modify-save under one lock, so a login completing beside a
    /// token refresh cannot lose either write, in another program neither.
    fn update(path: &Path, change: impl FnOnce(&mut Store)) -> Result<(), McpError> {
        static STORE_LOCK: Mutex<()> = Mutex::new(());
        let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _others = lock_beside(path, "lock");
        let mut store = Store::load(path);
        change(&mut store);
        store.save(path)
    }
}

/// Keeps other programs out of the same lock until it is dropped. `None`
/// when files cannot be locked here; then it goes on without.
fn lock_beside(path: &Path, extension: &str) -> Option<std::fs::File> {
    std::fs::create_dir_all(path.parent()?).ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension(extension))
        .ok()?;
    #[cfg(unix)]
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).ok()?;
    Some(file)
}

/// Where the sign-ins of the person at this computer are.
static SHARED: OnceLock<PathBuf> = OnceLock::new();

/// Keeps the sign-ins of this program in `file` instead of one file in each
/// workspace, so that a person signs in to a server once. A server for
/// several people never calls this: its sign-ins stay its own.
pub fn share_sign_ins(file: PathBuf) {
    let _ = SHARED.set(file);
}

/// Well-known URL candidates for the protected-resource metadata:
/// RFC 9728 inserts the resource path between `.well-known` and the
/// rest; some hosts expose it at the origin instead. `url` is the MCP
/// endpoint.
fn resource_metadata_candidates(url: &str) -> Vec<String> {
    let trimmed = url.trim_end_matches('/');
    let mut out = Vec::new();
    if let Some((origin, path)) = trimmed.split_once("://") {
        if let Some(slash) = path.find('/') {
            // Origin + standard path-insertion layouts.
            let base = format!("{origin}://{}", &path[..slash]);
            out.push(format!(
                "{base}/.well-known/oauth-protected-resource{}",
                path[slash..].trim_end_matches('/')
            ));
            out.push(format!("{base}/.well-known/oauth-protected-resource"));
        } else {
            out.push(format!("{trimmed}/.well-known/oauth-protected-resource"));
        }
    }
    out
}

fn oauth_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(HTTP_TIMEOUT)
        .timeout(HTTP_TIMEOUT)
        .build()
        .expect("http client built")
}

/// In-memory snapshot of one server's token cache, shared by every
/// connection the host opens against it.
pub struct OAuthRuntime {
    params: OAuthParams,
    tokens: RwLock<Option<TokenSet>>,
    /// Single-flights renewals: with rotating refresh tokens, a second
    /// concurrent refresh would present an already-spent token.
    refresh_lock: tokio::sync::Mutex<()>,
    /// Bumped whenever the access token changes.
    generation: AtomicU64,
}

/// The saved tokens of this server, when they were issued for its URL.
fn stored_tokens(params: &OAuthParams) -> Option<TokenSet> {
    let set = Store::load(&params.store_path).tokens.remove(&params.key)?;
    let is_its = set.url.as_ref().is_none_or(|url| *url == params.url);
    is_its.then_some(set)
}

impl std::fmt::Debug for OAuthRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthRuntime")
            .field("server", &self.params.server)
            .field("url", &self.params.url)
            .finish_non_exhaustive()
    }
}

impl OAuthRuntime {
    /// Loads the cached token set (if any); an expired token is kept
    /// and repaired by the next request's refresh.
    pub fn session(params: OAuthParams) -> Arc<Self> {
        let tokens = stored_tokens(&params);
        Arc::new(Self {
            params,
            tokens: RwLock::new(tokens),
            refresh_lock: tokio::sync::Mutex::new(()),
            generation: AtomicU64::new(0),
        })
    }

    pub fn params(&self) -> &OAuthParams {
        &self.params
    }

    pub fn has_token(&self) -> bool {
        self.tokens.read().expect("oauth token lock").is_some()
    }

    /// Identifies the current access token (store changes included); pass
    /// it to [`OAuthRuntime::refresh_after`] to renew at most once per
    /// rejection.
    pub fn generation(&self) -> u64 {
        self.sync_from_store();
        self.generation.load(Ordering::SeqCst)
    }

    /// Adopts the store's current tokens. The store is the shared truth
    /// between this long-lived session and everything else touching the
    /// same server: a login completing, a sign-out, or a probe client that
    /// rotated the refresh token. Without this a running agent would keep
    /// presenting spent tokens until restart.
    fn sync_from_store(&self) -> Option<TokenSet> {
        let stored = stored_tokens(&self.params);
        let mut tokens = self.tokens.write().expect("oauth token lock");
        let changed = tokens.as_ref().map(|set| &set.access_token)
            != stored.as_ref().map(|set| &set.access_token);
        if changed {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        tokens.clone_from(&stored);
        stored
    }

    /// Walks resource metadata → issuer → endpoints. Only the first
    /// non-empty authorization server is used (one client per host).
    async fn endpoints(&self) -> Result<AuthorizationServerMetadata, McpError> {
        let client = oauth_client();
        let mut metadata_urls = Vec::new();
        // Candidate layouts first; the caller may add the canonical URL
        // from the WWW-Authenticate challenge later.
        metadata_urls.extend(resource_metadata_candidates(&self.params.url));
        for url in &metadata_urls {
            let response = client
                .get(url)
                .timeout(HTTP_TIMEOUT)
                .send()
                .await
                .map_err(|e| McpError::Http(format!("resource metadata request failed: {e}")))?;
            if response.status().is_success() {
                let metadata: ProtectedResourceMetadata = response
                    .json()
                    .await
                    .map_err(|e| McpError::Protocol(format!("resource metadata decode: {e}")))?;
                let Some(issuer) = metadata.authorization_servers.first().cloned() else {
                    continue;
                };
                let well_known = format!(
                    "{}/.well-known/oauth-authorization-server",
                    issuer.trim_end_matches('/')
                );
                let server_metadata = client
                    .get(&well_known)
                    .timeout(HTTP_TIMEOUT)
                    .send()
                    .await
                    .map_err(|e| {
                        McpError::Http(format!("authorization metadata request failed: {e}"))
                    })?
                    .error_for_status()
                    .map_err(|e| McpError::Protocol(format!("authorization metadata: {e}")))?
                    .json::<AuthorizationServerMetadata>()
                    .await
                    .map_err(|e| {
                        McpError::Protocol(format!("authorization metadata decode: {e}"))
                    })?;
                return Ok(server_metadata);
            }
        }
        Err(McpError::NeedsAuth)
    }

    /// Dynamic client registration (RFC 7591); falls back to an error
    /// when the server declares no registration endpoint (pre-registered
    /// client ids arrive via config instead).
    async fn register_client(&self) -> Result<String, McpError> {
        let metadata = self.endpoints().await?;
        let Some(registration) = &metadata.registration_endpoint else {
            return Err(McpError::NeedsAuth);
        };
        let body = serde_json::json!({
            "client_name": format!("agentos-{}", self.params.server),
            "redirect_uris": [self.params.redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        });
        let registered: RegistrationResponse = oauth_client()
            .post(registration)
            .timeout(HTTP_TIMEOUT)
            .json(&body)
            .send()
            .await
            .map_err(|e| McpError::Http(format!("client registration failed: {e}")))?
            .error_for_status()
            .map_err(|e| McpError::Protocol(format!("client registration: {e}")))?
            .json()
            .await
            .map_err(|e| McpError::Protocol(format!("client registration decode: {e}")))?;
        Ok(registered.client_id)
    }

    /// The current bearer token, refreshing first when the cached one
    /// is past its expiry. No token or a dead refresh path yields
    /// [`McpError::NeedsAuth`]: interactive sign-in is required.
    pub async fn bearer(&self) -> Result<String, McpError> {
        let current = self.sync_from_store();
        let seen = self.generation.load(Ordering::SeqCst);
        match current {
            Some(set) if set.expires_at_ms.map(|at| now_ms() < at).unwrap_or(true) => {
                Ok(set.access_token)
            }
            Some(set) if set.refresh_token.is_some() => {
                self.refresh_after(seen).await?;
                let fresh = self.tokens.read().expect("oauth token lock").clone();
                fresh.map(|s| s.access_token).ok_or(McpError::NeedsAuth)
            }
            _ => Err(McpError::NeedsAuth),
        }
    }

    /// Silent renewal with the refresh token; a rejected refresh is the
    /// canonical `NeedsAuth` situation (the user signs in again).
    pub async fn refresh(&self) -> Result<(), McpError> {
        self.refresh_after(self.generation()).await
    }

    /// [`OAuthRuntime::refresh`] unless the token has already changed since
    /// `seen`: concurrent calls rejected with the same expired token share
    /// one renewal.
    pub async fn refresh_after(&self, seen: u64) -> Result<(), McpError> {
        let _flight = self.refresh_lock.lock().await;
        // Another program with the same sign-in would spend the same token.
        let store = self.params.store_path.clone();
        let others = tokio::task::spawn_blocking(move || lock_beside(&store, "refresh.lock"));
        let _others = others.await;
        if self.generation() != seen {
            return Ok(());
        }
        let refresh_token = self
            .tokens
            .read()
            .expect("oauth token lock")
            .clone()
            .and_then(|set| set.refresh_token)
            .ok_or(McpError::NeedsAuth)?;
        let metadata = self.endpoints().await?;
        let client_id = Store::load(&self.params.store_path)
            .tokens
            .get(&self.params.key)
            .map(|set| set.client_id.clone())
            .ok_or(McpError::NeedsAuth)?;
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("client_id", client_id.as_str()),
        ];
        let response = oauth_client()
            .post(&metadata.token_endpoint)
            .timeout(HTTP_TIMEOUT)
            .form(&form)
            .send()
            .await
            .map_err(|e| McpError::Http(format!("token refresh failed: {e}")))?;
        let status = response.status();
        // Only an authoritative refusal means "sign in again"; a token
        // endpoint outage must not read as a lost login.
        if status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNAUTHORIZED
        {
            return Err(McpError::NeedsAuth);
        }
        if !status.is_success() {
            return Err(McpError::Http(format!(
                "token refresh failed: http status {status}"
            )));
        }
        let issued: TokenResponse = response
            .json()
            .await
            .map_err(|e| McpError::Protocol(format!("token refresh decode: {e}")))?;
        self.persist_tokens(issued, client_id);
        Ok(())
    }

    fn persist_tokens(&self, issued: TokenResponse, client_id: String) {
        let expires_at_ms = issued
            .expires_in
            .map(|secs| now_ms().saturating_add(secs.saturating_mul(1_000)));
        // RFC 6749 section 6: a refresh response may omit the refresh token,
        // in which case the old one stays valid. Dropping it would end the
        // session at the next expiry.
        let previous_refresh = self
            .tokens
            .read()
            .expect("oauth token lock")
            .as_ref()
            .and_then(|set| set.refresh_token.clone());
        let set = TokenSet {
            access_token: issued.access_token,
            refresh_token: issued.refresh_token.or(previous_refresh),
            expires_at_ms,
            client_id,
            url: Some(self.params.url.clone()),
        };
        let key = self.params.key.clone();
        let stored = set.clone();
        if let Err(error) = Store::update(&self.params.store_path, |store| {
            store.tokens.insert(key.clone(), stored);
            store.pending.remove(&key);
        }) {
            tracing::warn!(
                target: "agentos_mcp",
                server = %self.params.server,
                %error,
                "mcp token store write failed; the new token lasts only until the next read"
            );
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.tokens.write().expect("oauth token lock") = Some(set);
    }
}

/// The interactive login start: metadata + registration + a persisted
/// pending state. Returns the URL to open in a browser.
pub async fn start_login(params: &OAuthParams) -> Result<String, McpError> {
    let runtime = OAuthRuntime::session(params.clone());
    let registration = runtime.register_client().await?;
    let metadata = runtime.endpoints().await?;
    let (code_verifier, code_challenge) = pkce_pair()?;

    // Scope defaults to whatever the authorization server advertises;
    // a dedicated `scope` config is a later addition, not a guess.
    let mut authorize = reqwest::Url::parse(&metadata.authorization_endpoint)
        .map_err(|e| McpError::Protocol(format!("authorization endpoint: {e}")))?;
    let mut query = authorize.query_pairs_mut();
    query.append_pair("response_type", "code");
    query.append_pair("client_id", &registration);
    query.append_pair("redirect_uri", &params.redirect_uri);
    query.append_pair("code_challenge", &code_challenge);
    query.append_pair("code_challenge_method", "S256");
    query.append_pair("resource", &params.url);
    let state = random_state();
    query.append_pair("state", &state);
    if !metadata.scopes_supported.is_empty() {
        query.append_pair("scope", &metadata.scopes_supported.join(" "));
    }
    drop(query);

    let pending = PendingLogin {
        state: state.clone(),
        code_verifier,
        client_id: registration,
    };
    Store::update(&params.store_path, |store| {
        store.pending.insert(params.key.clone(), pending);
    })?;
    let authorize_url = authorize.to_string();
    Ok(authorize_url)
}

/// Completes a login from the browser callback: single-use state
/// check, authorization-code exchange, tokens persisted. Failed or
/// forged callbacks never overwrite an existing token set.
pub async fn complete_login(params: &OAuthParams, code: &str, state: &str) -> Result<(), McpError> {
    let store = Store::load(&params.store_path);
    let Some(pending) = store.pending.get(&params.key).cloned() else {
        return Err(McpError::Protocol(
            "no login in progress for this server".to_owned(),
        ));
    };
    // Constant-time-comparable length guard: a wrong state is a forged
    // callback; the string match itself stays plain (no secrets in it).
    if pending.state != state {
        return Err(McpError::Protocol("callback state mismatch".to_owned()));
    }
    let metadata = {
        let runtime = OAuthRuntime::session(params.clone());
        runtime.endpoints().await?
    };
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("code_verifier", pending.code_verifier.as_str()),
        ("redirect_uri", params.redirect_uri.as_str()),
        ("client_id", pending.client_id.as_str()),
    ];
    let issued: TokenResponse = oauth_client()
        .post(&metadata.token_endpoint)
        .timeout(HTTP_TIMEOUT)
        .form(&form)
        .send()
        .await
        .map_err(|e| McpError::Http(format!("token exchange failed: {e}")))?
        .error_for_status()
        .map_err(|e| McpError::Protocol(format!("token exchange: {e}")))?
        .json()
        .await
        .map_err(|e| McpError::Protocol(format!("token exchange decode: {e}")))?;

    let runtime = OAuthRuntime::session(params.clone());
    runtime.persist_tokens(issued, pending.client_id);
    Ok(())
}

/// Removes any stored tokens for one server (the `/mcp`-panel "clear
/// authentication" semantic).
pub fn clear_credentials(params: &OAuthParams) {
    let _ = Store::update(&params.store_path, |store| {
        store.tokens.remove(&params.key);
    });
}

/// OAuth params for one configured HTTP server: the store lives under
/// the workspace (same trust domain as other local secrets) unless
/// [`share_sign_ins`] named another file, and the callback lands on the
/// host's public MCP surface.
pub fn params_for(server: &str, url: &str, workspace: &Path, public_base: &str) -> OAuthParams {
    let (store_path, key) = match SHARED.get() {
        // Two projects can give different servers the same name.
        Some(file) => (file.clone(), url),
        None => (workspace.join(".agentos").join("mcp-auth.json"), server),
    };
    OAuthParams {
        server: server.to_owned(),
        key: key.to_owned(),
        url: url.to_owned(),
        redirect_uri: format!(
            "{}/api/v1/mcp/servers/{}/callback",
            public_base.trim_end_matches('/'),
            server
        ),
        store_path,
    }
}
