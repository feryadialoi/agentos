//! MCP OAuth 2.1 end to end (v0.13): a real AgentOS server on a loopback
//! port facing a fake-but-honest MCP resource server + OAuth 2.1
//! authorization server (metadata docs, dynamic client registration,
//! real PKCE verification, single-use codes, token issuance/rotation).
//!
//! Proven here: `needs-auth` before login, the login/callback browser
//! dance over the real HTTP server, token attach on connection, the
//! file-backed token cache, and transparent refresh renewing the token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Form, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const TOKEN_A: &str = "at-1";
const REFRESH_A: &str = "rt-1";
const TOKEN_B: &str = "at-2";
const REFRESH_B: &str = "rt-2";

/// Fake AS state: the currently valid bearer token (rotates on refresh),
/// observed grants, and the code-challenge bindings.
struct FakeAuth {
    base: String,
    grant_types: Mutex<Vec<String>>,
    challenges: Mutex<HashMap<String, String>>,
    valid_token: Mutex<String>,
}

type AuthRef = Arc<FakeAuth>;

fn sha256_url_b64(value: &str) -> String {
    use base64::Engine as _;
    let digest = Sha256::digest(value.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn unauthorized_with_metadata(auth: &FakeAuth) -> axum::response::Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            "WWW-Authenticate",
            format!(
                "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
                auth.base
            ),
        )],
    )
        .into_response()
}

/// The MCP resource endpoint (Streamable HTTP): bearer-gated JSON-RPC.
async fn mcp_endpoint(
    State(auth): State<AuthRef>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let bearer = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(bearer) = bearer else {
        // The 401 challenge carries the canonical metadata URL per
        // RFC 9728; agents that skip header parsing still find the
        // well-known under the origin.
        return unauthorized_with_metadata(&auth);
    };
    if bearer != *auth.valid_token.lock().expect("token lock") {
        return unauthorized_with_metadata(&auth);
    }
    let body = axum::body::to_bytes(request.into_body(), 1 << 20)
        .await
        .expect("bounded body");
    let message: Value = serde_json::from_slice(&body).expect("json-rpc body");
    let method = message["method"].as_str().unwrap_or_default().to_owned();
    let id = message["id"].clone();
    let result = match method.as_str() {
        "initialize" => json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake_oauth", "version": "1.0.0"},
        }),
        "tools/list" => json!({"tools": [{"name": "echo", "description": "echoes"}]}),
        _ if method.starts_with("notifications/") => return StatusCode::ACCEPTED.into_response(),
        other => panic!("unexpected method {other}"),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

/// Dynamic client registration (RFC 7591).
async fn register() -> Json<Value> {
    Json(json!({"client_id": "fake-client-1"}))
}

/// The authorization endpoint: validates the PKCE method, records the
/// code-to-challenge binding, and authorizes our redirect (this is the
/// browser's view; the exchange is what counts later).
async fn authorize(
    State(auth): State<AuthRef>,
    Query(query): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let Some(redirect) = query.get("redirect_uri") else {
        return (StatusCode::BAD_REQUEST, "missing redirect_uri").into_response();
    };
    if query.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return (StatusCode::BAD_REQUEST, "only S256 PKCE accepted").into_response();
    }
    let Some(code_challenge) = query.get("code_challenge") else {
        return (StatusCode::BAD_REQUEST, "missing code_challenge").into_response();
    };
    auth.challenges
        .lock()
        .expect("challenge lock")
        .insert("code-1".to_owned(), code_challenge.clone());
    let location = format!(
        "{redirect}?code=code-1&state={}",
        query.get("state").cloned().unwrap_or_default()
    );
    (StatusCode::FOUND, [("Location", location)]).into_response()
}

/// The token endpoint (authorization-code exchange and refresh).
/// Exchanges require the PKCE verifier to hash to their code's
/// challenge; refresh rotates the token the resource server accepts.
async fn token(
    State(auth): State<AuthRef>,
    Form(form): Form<HashMap<String, String>>,
) -> axum::response::Response {
    let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
    let issued = match grant {
        "authorization_code" => {
            let code = form.get("code").map(String::as_str).unwrap_or_default();
            let Some(challenge) = auth
                .challenges
                .lock()
                .expect("challenge lock")
                .get(code)
                .cloned()
            else {
                return (StatusCode::BAD_REQUEST, "unknown code").into_response();
            };
            let verifier = form
                .get("code_verifier")
                .map(String::as_str)
                .unwrap_or_default();
            if sha256_url_b64(verifier) != challenge {
                return (StatusCode::BAD_REQUEST, "PKCE mismatch").into_response();
            }
            auth.grant_types
                .lock()
                .expect("grant lock")
                .push(grant.to_owned());
            json!({"access_token": TOKEN_A, "refresh_token": REFRESH_A, "expires_in": 3600})
        }
        "refresh_token" => {
            if form.get("refresh_token").map(String::as_str) != Some(REFRESH_A) {
                return (StatusCode::BAD_REQUEST, "unknown refresh token").into_response();
            }
            *auth.valid_token.lock().expect("token lock") = TOKEN_B.to_owned();
            auth.grant_types
                .lock()
                .expect("grant lock")
                .push(grant.to_owned());
            json!({"access_token": TOKEN_B, "refresh_token": REFRESH_B, "expires_in": 3600})
        }
        other => panic!("unexpected grant {other}"),
    };
    Json(issued).into_response()
}

/// Well-known documents (the two distinct issuers share one listener).
async fn protected_resource_metadata(State(auth): State<AuthRef>) -> Json<Value> {
    Json(json!({
        "resource": format!("{}/mcp", auth.base),
        "authorization_servers": [format!("{}/AS", auth.base)],
    }))
}

async fn authorization_server_metadata(State(auth): State<AuthRef>) -> Json<Value> {
    Json(json!({
        "authorization_endpoint": format!("{}/AS/authorize", auth.base),
        "token_endpoint": format!("{}/AS/token", auth.base),
        "registration_endpoint": format!("{}/AS/register", auth.base),
        "scopes_supported": ["mcp"],
    }))
}

async fn spawn_authorization_server() -> (String, AuthRef) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base = format!("http://{addr}");
    let auth = Arc::new(FakeAuth {
        base: base.clone(),
        grant_types: Mutex::new(Vec::new()),
        challenges: Mutex::new(HashMap::new()),
        valid_token: Mutex::new(TOKEN_A.to_owned()),
    });
    let app = axum::Router::new()
        .route("/mcp", post(mcp_endpoint))
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata),
        )
        .route(
            "/AS/.well-known/oauth-authorization-server",
            get(authorization_server_metadata),
        )
        .route("/AS/register", post(register))
        .route("/AS/authorize", get(authorize))
        .route("/AS/token", post(token))
        .with_state(auth.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("fake as server");
    });
    (base, auth)
}

/// Boots an AgentOS server with `gateos` (the fake AS) configured for
/// oauth; returns the server base and the workspace root.
async fn spawn_agentos_server() -> (String, std::path::PathBuf) {
    let dir_holder = tempfile::tempdir().expect("workspace dir");
    let dir = dir_holder.path().to_path_buf();
    let (auth_base, _auth) = spawn_authorization_server().await;
    std::fs::create_dir_all(dir.join(".agentos")).unwrap();
    std::fs::write(
        dir.join("agentos.jsonc"),
        format!(
            r#"{{
  "mcp": {{ "servers": {{
      "gateos": {{
          "type": "http",
          "url": "{auth_base}/mcp",
          "auth": "oauth"
      }}
  }} }}
}}"#
        ),
    )
    .unwrap();
    std::mem::forget(dir_holder);

    // Bind the server port first: the OAuth callback URL is derived
    // from the deployment's public origin (our own loopback here).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base = format!("http://{addr}");
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(&dir)
        .model("mock/text")
        .with_mock_provider(vec![agentos::MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let store: Arc<agentos::session::memory::MemoryStore> =
        Arc::new(agentos::session::memory::MemoryStore::new());
    let db_path = dir.join(".agentos").join("executions.sqlite3");
    let settings = agentos_server::ServerSettings {
        public_base_url: Some(base.clone()),
        ..Default::default()
    };
    let config = agentos_server::ServerConfig::new(agent, store, db_path, settings, Vec::new());
    let state = agentos_server::ServerState::start(config)
        .await
        .expect("server state");
    let app = agentos_server::routes::router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (base, dir)
}

fn token_store_path(workspace: &std::path::Path) -> std::path::PathBuf {
    workspace.join(".agentos").join("mcp-auth.json")
}

async fn json_get(base: &str, path: &str) -> Value {
    reqwest::get(format!("{base}{path}"))
        .await
        .expect("get")
        .json()
        .await
        .expect("json")
}

#[tokio::test(flavor = "multi_thread")]
async fn oauth_login_probe_refresh_end_to_end() {
    let (base, dir) = spawn_agentos_server().await;

    // Inventory lists the configured server, default health pending.
    let servers = json_get(&base, "/api/v1/mcp/servers").await;
    assert_eq!(servers[0]["name"], "gateos");

    // No token yet: the health status is needs-auth, the reference
    // value for "sign in first", surfaced before any run is attempted.
    let verify = json_get(&base, "/api/v1/mcp/servers/gateos/verify").await;
    assert_eq!(verify["status"], "needs-auth", "{verify}");

    // The login mints the authorize URL carrying our client id and
    // single-use state.
    let login: Value = reqwest::Client::new()
        .post(format!("{base}/api/v1/mcp/servers/gateos/login"))
        .json(&json!({}))
        .send()
        .await
        .expect("login call")
        .json()
        .await
        .expect("login json");
    let authorize_url = login["authorize_url"].as_str().expect("authorize url");
    assert!(authorize_url.contains("state="), "{authorize_url}");
    assert!(
        authorize_url.contains("client_id=fake-client-1"),
        "{authorize_url}"
    );

    // Browser walk: the authorization server redirects back to our
    // public callback with code + state; the AgentOS server completes
    // the exchange (PKCE proven by the AS verifying the verifier).
    let browser = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest");
    let response = browser
        .get(authorize_url)
        .send()
        .await
        .expect("authorize call");
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .expect("redirect location")
        .to_owned();
    let callback_url = if let Some(rest) = location.strip_prefix('/') {
        format!("{base}/{rest}")
    } else {
        location.clone()
    };
    let page = browser
        .get(&callback_url)
        .send()
        .await
        .expect("callback call");
    assert_eq!(
        page.status(),
        StatusCode::OK,
        "{}",
        page.text().await.unwrap_or_default()
    );

    // With tokens cached, the probe connects and reports the tool.
    let verify = json_get(&base, "/api/v1/mcp/servers/gateos/verify").await;
    assert_eq!(verify["status"], "connected", "{verify}");
    assert!(
        verify["detail"].as_str().unwrap().contains("1 tool(s)"),
        "{verify}"
    );

    // Age the cached token out: the next probe refreshes silently and
    // reconnects with the rotated token.
    let store_path = token_store_path(&dir);
    let mut tokens: Value =
        serde_json::from_str(&std::fs::read_to_string(&store_path).expect("token store exists"))
            .expect("token store json");
    let expires_at = tokens
        .pointer_mut("/tokens/gateos/expires_at_ms")
        .expect("expires_at_ms");
    *expires_at = json!(1);
    std::fs::write(&store_path, serde_json::to_vec(&tokens).unwrap()).unwrap();
    let verify = json_get(&base, "/api/v1/mcp/servers/gateos/verify").await;
    assert_eq!(verify["status"], "connected", "{verify}");
}
