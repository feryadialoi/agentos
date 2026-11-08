//! MCP server status surface (Claude-Code-convention management, web: the
//! same health model the provider registry exposes): configuration
//! inventory plus a live verify probe per server.
//!
//! Trust model matches the config file's: `command`, `args`, and `url`
//! are shown as written (readers are operators who can already read the
//! config); `${VAR}` references stay unexpanded, and `env` / `headers`
//! values are never returned — key names only. Verify errors strip URL
//! paths and query strings (`scheme://host` only), because expanded
//! values can carry secrets.
//!
//! The operator actions (reconnect, toggle, logout, OAuth callback) act on
//! the running agent's [`agentos::mcp_hub::McpHub`] when it has one, so they
//! take effect without a restart; status reads prefer the hub's live view.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use agentos::config::McpServerEntry;
use agentos::mcp_hub::{ConnectOutcome, ServerHealth};
use agentos::mcp_registration::transport_for;
use agentos_gateway::Catalog;
use agentos_gateway::domain::{ConversationAddress, MessageProvider};
use agentos_mcp::client::Transport;

use crate::api::ApiError;
use crate::state::ServerState;

/// What the action layer knows about a server's health, as data. The words
/// live in the gateway message catalog (ADR 0039): chat replies render with
/// the deployment's catalog (locale and `templates` apply) and the HTTP API
/// renders with [`Catalog::english()`], so its text does not change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpDetail {
    /// Switched off with the runtime toggle.
    Disabled,
    /// A probe connected and listed `tools` tools.
    Connected {
        tools: usize,
        protocol: Option<String>,
    },
    /// A probe connected without a tool list.
    ConnectedNoTools,
    /// A probe gave up after `seconds`.
    Timeout { seconds: u64 },
    /// The server wants an OAuth sign-in.
    NeedsAuth,
    /// Failure text from the MCP client or hub, URL paths already
    /// redacted. Not ours to reword, so it is shown as is.
    Upstream(String),
}

impl McpDetail {
    /// Upstream failure text with URL paths and query strings stripped.
    fn upstream(text: &str) -> Self {
        Self::Upstream(redact_url_paths(text))
    }

    pub fn render(&self, catalog: &Catalog) -> String {
        match self {
            Self::Disabled => catalog.text("mcp.detail.disabled"),
            Self::Connected { tools, protocol } => {
                let protocol = protocol
                    .clone()
                    .unwrap_or_else(|| catalog.text("mcp.detail.protocol_unknown"));
                catalog.render(
                    "mcp.detail.connected",
                    &[("count", tools), ("protocol", &protocol)],
                )
            }
            Self::ConnectedNoTools => catalog.text("mcp.detail.connected_no_tools"),
            Self::Timeout { seconds } => {
                catalog.render("mcp.detail.timeout", &[("seconds", seconds)])
            }
            Self::NeedsAuth => catalog.text("mcp.detail.needs_auth"),
            Self::Upstream(text) => text.clone(),
        }
    }
}

/// Why an action-layer call failed, as data (rendered like [`McpDetail`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpActionError {
    /// No server by that name in the config file.
    NotConfigured { server: String },
    /// OAuth was asked of a server without a `url`.
    OAuthNeedsUrl { server: String },
    /// The config file did not load; the cause is in the server log.
    Internal,
    /// Failure text from the MCP client or OAuth flow, shown as is.
    Upstream(String),
}

impl McpActionError {
    pub fn render(&self, catalog: &Catalog) -> String {
        match self {
            Self::NotConfigured { server } => {
                catalog.render("mcp.error.not_configured", &[("server", server)])
            }
            Self::OAuthNeedsUrl { server } => {
                catalog.render("mcp.error.oauth_needs_url", &[("server", server)])
            }
            Self::Internal => catalog.text("mcp.error.internal"),
            Self::Upstream(text) => text.clone(),
        }
    }
}

/// English text, for logs and the HTTP API.
impl std::fmt::Display for McpActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render(&Catalog::english()))
    }
}

/// Runtime state for one configured MCP server: the Claude-Code health
/// model (`Connected / Failed / Needs authentication / Pending
/// approval`) plus the toggle. The server agent's live connections sit in
/// its hub; this manager is the control + status surface shared with
/// agents built per run (workflow roles consult it at build time).
pub struct McpEntryState {
    enabled: std::sync::atomic::AtomicBool,
    status: std::sync::RwLock<String>,
    error: std::sync::RwLock<Option<McpDetail>>,
    checked_at_ms: std::sync::RwLock<u64>,
}

/// Server-wide MCP control manager. Seeded from config at startup so a
/// restart resets the runtime toggles (declaring intent lives in the
/// config file; runtime state is session state).
#[derive(Default)]
pub struct McpManager {
    entries: std::sync::RwLock<std::collections::BTreeMap<String, McpEntryState>>,
}

const STATUS_PENDING: &str = "pending";
const STATUS_NEEDS_AUTH: &str = "needs-auth";
const STATUS_DISABLED: &str = "disabled";

/// Read-only snapshot of one runtime entry.
#[derive(Debug, Clone)]
struct McpEntrySnapshot {
    enabled: bool,
    status: String,
    error: Option<McpDetail>,
    checked_at_ms: u64,
}

impl McpEntrySnapshot {
    fn of(entry: &McpEntryState) -> Self {
        Self {
            enabled: entry.enabled.load(std::sync::atomic::Ordering::SeqCst),
            status: entry.status.read().expect("status lock").clone(),
            error: entry.error.read().expect("error lock").clone(),
            checked_at_ms: *entry.checked_at_ms.read().expect("checked lock"),
        }
    }
}

impl McpManager {
    pub fn from_config(config: &agentos::config::Config) -> Arc<Self> {
        let servers = config
            .mcp
            .as_ref()
            .and_then(|m| m.servers.clone())
            .unwrap_or_default();
        let manager = Self::default();
        {
            let mut entries = manager.entries.write().expect("mcp manager lock");
            entries.clear();
            for name in servers.into_keys() {
                entries.insert(
                    name,
                    McpEntryState {
                        enabled: std::sync::atomic::AtomicBool::new(true),
                        status: std::sync::RwLock::new(STATUS_PENDING.to_owned()),
                        error: std::sync::RwLock::new(None),
                        checked_at_ms: std::sync::RwLock::new(0),
                    },
                );
            }
        }
        Arc::new(manager)
    }

    /// The enforcement handle handed to the run engine: a disabled
    /// server is skipped at agent build with one warning.
    pub fn control(self: &Arc<Self>) -> Arc<dyn agentos::mcp_registration::McpRuntimeControl> {
        Arc::new(ManagerControl(Arc::downgrade(self)))
    }

    fn entry(&self, name: &str) -> Option<McpEntrySnapshot> {
        self.entries
            .read()
            .ok()?
            .get(name)
            .map(McpEntrySnapshot::of)
    }

    fn record(&self, name: &str, status: &str, error: Option<McpDetail>) {
        let entries = self.entries.read().expect("mcp manager lock");
        let Some(entry) = entries.get(name) else {
            return;
        };
        *entry.status.write().expect("status lock") = status.to_owned();
        *entry.error.write().expect("error lock") = error;
        *entry.checked_at_ms.write().expect("checked lock") = agentos_team::now_ms();
    }
}

/// The status shown to operators: the running agent's live view when it
/// has one, because a probe result ages but the hub tracks real calls.
fn live_snapshot(state: &Arc<ServerState>, name: &str) -> Option<McpEntrySnapshot> {
    let mut snapshot = state.mcp.entry(name);
    let health = state.agent.mcp_hub().and_then(|hub| hub.health(name));
    if let (Some(snapshot), Some(health)) = (snapshot.as_mut(), health) {
        let (status, error) = match health {
            ServerHealth::Connected { .. } => (VERIFY_CONNECTED, None),
            ServerHealth::NeedsAuth(detail) => {
                (STATUS_NEEDS_AUTH, Some(McpDetail::upstream(&detail)))
            }
            ServerHealth::Disconnected(detail) => {
                (VERIFY_FAILED, Some(McpDetail::upstream(&detail)))
            }
            ServerHealth::Disabled => (STATUS_DISABLED, Some(McpDetail::Disabled)),
        };
        snapshot.status = status.to_owned();
        snapshot.error = error;
    }
    snapshot
}

/// Control adapter over manager state (weak ref: not a state leak).
struct ManagerControl(std::sync::Weak<McpManager>);

impl agentos::mcp_registration::McpRuntimeControl for ManagerControl {
    fn enabled(&self, server: &str) -> bool {
        let Some(manager) = self.0.upgrade() else {
            return true;
        };
        let entries = manager.entries.read().expect("mcp manager lock");
        entries
            .get(server)
            .map(|e| e.enabled.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(true)
    }
}

/// Configuration inventory of one MCP server: values as written in the
/// config file plus the runtime health from [`McpManager`].
#[derive(Debug, Serialize)]
struct McpServerView {
    name: String,
    /// `"stdio"` or `"http"`; stdio is the default interpretation.
    transport: String,
    command: Option<String>,
    args: Vec<String>,
    url: Option<String>,
    /// `${VAR}`-unexpanded, as configured.
    env_keys: Vec<String>,
    header_keys: Vec<String>,
    /// Configured per-request tool-call deadline, milliseconds.
    timeout_ms: Option<u64>,
    /// Runtime toggle state (`false` = next agent builds skip this).
    enabled: bool,
    /// `pending | connected | failed | needs-auth | disabled`.
    status: String,
    /// Redacted failure detail from the last probe, when failed.
    error: Option<String>,
    checked_at_ms: u64,
}

/// One server's health check outcome (also the recording surface for
/// the manager).
#[derive(Debug)]
struct ProbeResult {
    name: String,
    status: String,
    checked_at_ms: u64,
    /// Tool summary on success; failure detail (redacted) on failure.
    detail: McpDetail,
    tool_count: Option<usize>,
}

/// The HTTP body of a probe: [`ProbeResult`] with its detail in English.
#[derive(Debug, Serialize)]
struct McpVerifyResult {
    name: String,
    status: String,
    checked_at_ms: u64,
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_count: Option<usize>,
}

impl ProbeResult {
    fn http_body(self) -> McpVerifyResult {
        McpVerifyResult {
            detail: Some(self.detail.render(&Catalog::english())),
            name: self.name,
            status: self.status,
            checked_at_ms: self.checked_at_ms,
            tool_count: self.tool_count,
        }
    }
}

// Probe paths report the same reference statuses.

fn load_servers(state: &Arc<ServerState>) -> Result<Vec<(String, McpServerEntry)>, ApiError> {
    let workspace = state.agent.workspace();
    let config = agentos::config::Config::load(workspace)
        .map_err(|e| ApiError::internal(format!("config: {e}")))?;
    Ok(config
        .mcp
        .and_then(|m| m.servers)
        .unwrap_or_default()
        .into_iter()
        .collect())
}

/// `GET /api/v1/mcp/servers`: every configured server with its values as
/// written (no secrets order) and the runtime health from the manager.
pub async fn list_servers(State(state): State<Arc<ServerState>>) -> Response {
    let servers = match load_servers(&state) {
        Ok(servers) => servers,
        Err(e) => return e.into_response(),
    };
    let english = Catalog::english();
    Json(
        servers
            .into_iter()
            .map(|(name, entry)| {
                let runtime = live_snapshot(&state, &name);
                McpServerView {
                    transport: entry.transport.clone().unwrap_or_else(|| "stdio".into()),
                    name,
                    command: entry.command,
                    args: entry.args,
                    url: entry.url,
                    env_keys: entry.env.keys().cloned().collect(),
                    header_keys: entry.headers.keys().cloned().collect(),
                    timeout_ms: entry.timeout_ms,
                    enabled: runtime.as_ref().map(|r| r.enabled).unwrap_or(true),
                    status: runtime
                        .as_ref()
                        .map(|r| r.status.clone())
                        .unwrap_or_else(|| STATUS_PENDING.to_owned()),
                    error: runtime
                        .as_ref()
                        .and_then(|r| r.error.as_ref())
                        .map(|detail| detail.render(&english)),
                    checked_at_ms: runtime.map(|r| r.checked_at_ms).unwrap_or(0),
                }
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// Records one probe outcome into the manager so status surfaces before
/// anyone runs a workflow.
fn record_probe(manager: &McpManager, name: &str, result: &ProbeResult) {
    let error = (result.status != VERIFY_CONNECTED).then(|| result.detail.clone());
    manager.record(name, &result.status, error);
}

// ------------------------------------------------------------- action layer
//
// The gateway chat surface (`/mcp ...`) drives the same operations the
// HTTP endpoints do; these functions are that shared layer, so the two
// surfaces cannot fork behavior. Outcomes and errors are data
// ([`McpDetail`], [`McpActionError`]); each surface renders the words.

/// One configured server's runtime view (gateway-facing summary).
#[derive(Debug, Clone)]
pub struct ServerRuntime {
    pub name: String,
    pub transport: String,
    pub status: String,
    pub enabled: bool,
    pub detail: Option<McpDetail>,
}

pub fn runtime_view(state: &Arc<ServerState>, name: &str, entry: &McpServerEntry) -> ServerRuntime {
    let runtime = live_snapshot(state, name);
    ServerRuntime {
        name: name.to_owned(),
        transport: entry.transport.clone().unwrap_or_else(|| "stdio".into()),
        status: runtime
            .as_ref()
            .map(|r| r.status.clone())
            .unwrap_or_else(|| STATUS_PENDING.to_owned()),
        enabled: runtime.as_ref().map(|r| r.enabled).unwrap_or(true),
        detail: runtime.as_ref().and_then(|r| r.error.clone()),
    }
}

pub fn configured(
    state: &Arc<ServerState>,
    name: &str,
) -> Result<(String, McpServerEntry), McpActionError> {
    list_configured(state)?
        .into_iter()
        .find(|(n, _)| n == name)
        .ok_or_else(|| McpActionError::NotConfigured {
            server: name.to_owned(),
        })
}

/// Every configured server. A config file that does not load is logged by
/// [`load_servers`] and reported as [`McpActionError::Internal`].
pub fn list_configured(
    state: &Arc<ServerState>,
) -> Result<Vec<(String, McpServerEntry)>, McpActionError> {
    load_servers(state).map_err(|_| McpActionError::Internal)
}

/// Reconnect semantics for the shared action layer (`/mcp reconnect`, the
/// post-login probe): a success puts the server's tools in front of the
/// running agent. A disabled server stays off and is not contacted.
pub async fn probe_and_record(
    state: &Arc<ServerState>,
    name: &str,
) -> Result<(ServerRuntime, Option<usize>), McpActionError> {
    let (_, entry) = configured(state, name)?;
    if state
        .mcp
        .entry(name)
        .is_some_and(|snapshot| !snapshot.enabled)
    {
        state
            .mcp
            .record(name, STATUS_DISABLED, Some(McpDetail::Disabled));
        return Ok((runtime_view(state, name, &entry), None));
    }
    let result = reconnect_live(state, name, &entry).await;
    record_probe(state.mcp.as_ref(), name, &result);
    let mut view = runtime_view(state, name, &entry);
    view.detail = Some(result.detail);
    Ok((view, result.tool_count))
}

/// Tool catalog of a connected server (a live connection that is not
/// cached: the run engine makes its own connections).
pub async fn tools(
    state: &Arc<ServerState>,
    name: &str,
) -> Result<Vec<(String, String)>, McpActionError> {
    let (_, entry) = configured(state, name)?;
    let transport = transport_for(name, &entry).map_err(McpActionError::Upstream)?;
    let workspace = state.agent.workspace();
    let oauth = agentos::mcp_registration::oauth_runtime_for(name, &entry, workspace)
        .map_err(McpActionError::Upstream)?;
    let (_client, descriptors) = agentos_mcp::Client::connect_transport_with(&transport, oauth)
        .await
        .map_err(|e| McpActionError::Upstream(e.to_string()))?;
    let tools = descriptors
        .iter()
        .filter_map(|d| {
            Some((
                d.get("name").and_then(Value::as_str)?.to_owned(),
                d.get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ))
        })
        .collect();
    Ok(tools)
}

/// Applies a toggle everywhere it matters: the status surface, agents built
/// from now on, and the running agent's catalog.
fn set_enabled(state: &Arc<ServerState>, name: &str, enabled: bool) {
    let manager = state.mcp.as_ref();
    if !enabled {
        manager.record(name, STATUS_DISABLED, Some(McpDetail::Disabled));
    } else {
        // Re-enabled: back to pending until a probe (or run) says more.
        manager.record(name, STATUS_PENDING, None);
    }
    if let Ok(mut guard) = manager.entries.write() {
        if let Some(entry_state) = guard.get_mut(name) {
            entry_state
                .enabled
                .store(enabled, std::sync::atomic::Ordering::SeqCst);
        }
    }
    if let Some(hub) = state.agent.mcp_hub() {
        hub.set_enabled(name, enabled);
    }
}

pub fn apply_toggle(
    state: &Arc<ServerState>,
    name: &str,
    enabled: bool,
) -> Result<ServerRuntime, McpActionError> {
    let (_, entry) = configured(state, name)?;
    set_enabled(state, name, enabled);
    Ok(runtime_view(state, name, &entry))
}

pub async fn login_url(state: &Arc<ServerState>, name: &str) -> Result<String, McpActionError> {
    let (_, entry) = configured(state, name)?;
    let params = oauth_params(state, name, &entry)?;
    agentos_mcp::oauth::start_login(&params)
        .await
        .map_err(|e| McpActionError::Upstream(e.to_string()))
}

pub fn logout(state: &Arc<ServerState>, name: &str) -> Result<ServerRuntime, McpActionError> {
    let (name_of, entry) = configured(state, name)?;
    let params = oauth_params(state, name, &entry)?;
    agentos_mcp::oauth::clear_credentials(&params);
    if let Some(hub) = state.agent.mcp_hub() {
        hub.signed_out(name);
    }
    // A deliberately cleared OAuth server is not "never checked": it
    // needs a fresh sign-in before any run can use it again.
    state.mcp.record(&name_of, STATUS_NEEDS_AUTH, None);
    Ok(runtime_view(state, name, &entry))
}

/// Connects through the running agent's hub when it has one, so the result
/// is what the agent itself now uses; a host without a hub gets a plain
/// throwaway probe.
async fn reconnect_live(
    state: &Arc<ServerState>,
    name: &str,
    entry: &McpServerEntry,
) -> ProbeResult {
    let Some(hub) = state.agent.mcp_hub() else {
        return probe_server(state, name, entry).await;
    };
    let outcome = tokio::time::timeout(PROBE_TIMEOUT, hub.reconnect(name, entry)).await;
    match outcome {
        Err(_elapsed) => failed_result(name, probe_timeout(), VERIFY_FAILED),
        Ok(ConnectOutcome::Connected { tools, protocol }) => ProbeResult {
            name: name.to_owned(),
            status: VERIFY_CONNECTED.to_owned(),
            checked_at_ms: agentos_team::now_ms(),
            detail: McpDetail::Connected { tools, protocol },
            tool_count: Some(tools),
        },
        Ok(ConnectOutcome::NeedsAuth(_)) => {
            failed_result(name, McpDetail::NeedsAuth, STATUS_NEEDS_AUTH)
        }
        Ok(ConnectOutcome::Failed(detail)) => {
            failed_result(name, McpDetail::upstream(&detail), VERIFY_FAILED)
        }
    }
}

const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn probe_timeout() -> McpDetail {
    McpDetail::Timeout {
        seconds: PROBE_TIMEOUT.as_secs(),
    }
}

/// Shared probe body for verify and reconnect.
async fn probe_server(state: &Arc<ServerState>, name: &str, entry: &McpServerEntry) -> ProbeResult {
    match transport_for(name, entry)
        .map_err(|e| failed_result(name, McpDetail::upstream(&e), VERIFY_FAILED))
    {
        Err(result) => result,
        Ok(transport) => {
            let probe = tokio::time::timeout(
                PROBE_TIMEOUT,
                probe_transport(name, entry, state.agent.workspace(), &transport),
            )
            .await;
            match probe {
                Err(_elapsed) => failed_result(name, probe_timeout(), VERIFY_FAILED),
                Ok(Probe::Connected(tools, protocol)) => {
                    let tool_count = tools.as_ref().map(Vec::len);
                    ProbeResult {
                        name: name.to_owned(),
                        status: VERIFY_CONNECTED.to_owned(),
                        checked_at_ms: agentos_team::now_ms(),
                        detail: match tool_count {
                            Some(tools) => McpDetail::Connected { tools, protocol },
                            None => McpDetail::ConnectedNoTools,
                        },
                        tool_count,
                    }
                }
                Ok(Probe::Failed(detail)) => {
                    failed_result(name, McpDetail::upstream(&detail), VERIFY_FAILED)
                }
                Ok(Probe::NeedsAuth) => {
                    failed_result(name, McpDetail::NeedsAuth, STATUS_NEEDS_AUTH)
                }
            }
        }
    }
}

fn configured_server(state: &Arc<ServerState>, name: &str) -> Result<McpServerEntry, ApiError> {
    load_servers(state)?
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, entry)| entry)
        .ok_or_else(|| ApiError::not_found("mcp server", name))
}

const VERIFY_CONNECTED: &str = "connected";
const VERIFY_FAILED: &str = "failed";

/// `GET /api/v1/mcp/servers/{name}/verify`: spawn-or-connect the server,
/// list its tools, and drop the connection. The result is recorded in
/// the manager, so `/servers` reflects it until the next probe.
pub async fn verify_server(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Response {
    let entry = match configured_server(&state, &name) {
        Ok(entry) => entry,
        Err(e) => return e.into_response(),
    };
    let result = probe_server(&state, &name, &entry).await;
    record_probe(state.mcp.as_ref(), &name, &result);
    Json(result.http_body()).into_response()
}

/// `POST /api/v1/mcp/servers/{name}/reconnect`: force a fresh connection
/// and record it. A success takes effect in the running agent at once.
pub async fn reconnect_server(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Response {
    let entry = match configured_server(&state, &name) {
        Ok(entry) => entry,
        Err(e) => return e.into_response(),
    };
    let manager = state.mcp.as_ref();
    if let Some(snapshot) = manager.entry(&name) {
        if !snapshot.enabled {
            manager.record(&name, STATUS_DISABLED, Some(McpDetail::Disabled));
            return ApiError::conflict(format!(
                "mcp server {name} is disabled; enable it before reconnecting"
            ))
            .into_response();
        }
    }
    let result = reconnect_live(&state, &name, &entry).await;
    record_probe(manager, &name, &result);
    Json(result.http_body()).into_response()
}

/// `POST /api/v1/mcp/servers/{name}/toggle` body.
#[derive(Debug, Deserialize)]
pub struct ToggleRequest {
    pub enabled: bool,
}

/// `POST /api/v1/mcp/servers/{name}/toggle`: enable or disable a server for
/// the running agent and for agents built from now on. Disabling removes
/// its tools at once; enabling reconnects on the next catalog read.
pub async fn toggle_server(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
    Json(request): Json<ToggleRequest>,
) -> Response {
    if configured_server(&state, &name).is_err() {
        return ApiError::not_found("mcp server", &name).into_response();
    }
    set_enabled(&state, &name, request.enabled);
    Json(serde_json::json!({ "name": name, "enabled": request.enabled })).into_response()
}

/// OAuth params for one server against this deployment's workspace.
fn oauth_params(
    state: &Arc<ServerState>,
    name: &str,
    entry: &McpServerEntry,
) -> Result<agentos_mcp::oauth::OAuthParams, McpActionError> {
    let url = entry
        .url
        .clone()
        .ok_or_else(|| McpActionError::OAuthNeedsUrl {
            server: name.to_owned(),
        })?;
    let public_base = state
        .settings
        .public_base_url
        .clone()
        .or_else(|| std::env::var("AGENTOS_PUBLIC_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:4096".to_owned());
    Ok(agentos_mcp::oauth::params_for(
        name,
        &url,
        state.agent.workspace(),
        &public_base,
    ))
}

/// HTTP form of an [`oauth_params`] refusal: 409 with the English text.
fn oauth_http_error(error: &McpActionError) -> ApiError {
    ApiError::conflict(error.render(&Catalog::english()))
}

/// `POST /api/v1/mcp/servers/{name}/login`: walk metadata + dynamic
/// client registration and mint the single-use authorize URL (opened in
/// a browser; the identity provider redirects into `.../callback`).
pub async fn login_server(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
) -> Response {
    let entry = match configured_server(&state, &name) {
        Ok(entry) => entry,
        Err(e) => return e.into_response(),
    };
    let params = match oauth_params(&state, &name, &entry) {
        Ok(params) => params,
        Err(e) => return oauth_http_error(&e).into_response(),
    };
    match agentos_mcp::oauth::start_login(&params).await {
        Ok(authorize_url) => Json(serde_json::json!({
            "name": name,
            "status": "pending",
            "authorize_url": authorize_url,
        }))
        .into_response(),
        Err(e) => ApiError::internal(format!("oauth login: {e}")).into_response(),
    }
}

/// `GET /api/v1/mcp/servers/{name}/callback` (public): validate the
/// single-use state, exchange the code for tokens, and stage the server
/// back to `pending` so the next verify/run picks the token up.
pub async fn oauth_callback(
    State(state): State<Arc<ServerState>>,
    Path(name): Path<String>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let entry = match configured_server(&state, &name) {
        Ok(entry) => entry,
        Err(e) => return e.into_response(),
    };
    let params = match oauth_params(&state, &name, &entry) {
        Ok(params) => params,
        Err(e) => return oauth_http_error(&e).into_response(),
    };
    let (code, callback_state) = match (query.get("code"), query.get("state")) {
        (Some(code), Some(state_value)) => (code.clone(), state_value.clone()),
        _ => {
            return ApiError::bad_request("callback needs code and state").into_response();
        }
    };
    match agentos_mcp::oauth::complete_login(&params, &code, &callback_state).await {
        Ok(()) => {
            // The browser round trip is done: probe with the fresh
            // tokens right away and let the chat surface post the
            // verdict, so the operator does not have to ask with
            // /mcp show — the token-store write is the event.
            let notify_state = state.clone();
            let notify_name = name.clone();
            tokio::spawn(async move {
                match probe_and_record(&notify_state, &notify_name).await {
                    Ok((view, tool_count)) => {
                        notify_mcp_linked(
                            &notify_state,
                            &notify_name,
                            &view.status,
                            |catalog| view.detail.as_ref().map(|d| d.render(catalog)),
                            tool_count,
                        )
                        .await;
                    }
                    Err(error) => {
                        tracing::warn!(%error, server = %notify_name, "post-auth verify failed");
                        notify_mcp_linked(
                            &notify_state,
                            &notify_name,
                            VERIFY_FAILED,
                            |catalog| Some(error.render(catalog)),
                            None,
                        )
                        .await;
                    }
                }
            });
            state.mcp.record(&name, STATUS_PENDING, None);
            axum::response::Html("mcp: signed in. you can close this tab.").into_response()
        }
        Err(e) => ApiError::internal(format!("oauth callback: {e}")).into_response(),
    }
}

/// Posts the chat-side verdict of an OAuth round trip to the notify
/// channel (best-effort: the browser page already confirmed the
/// sign-in itself; this reports what the tokens achieved). `detail`
/// renders the probe's detail with the gateway's catalog.
async fn notify_mcp_linked(
    state: &Arc<ServerState>,
    name: &str,
    status: &str,
    detail: impl FnOnce(&Catalog) -> Option<String>,
    tool_count: Option<usize>,
) {
    let Some(app) = state.gateway.get() else {
        return; // gateway not bound: no chat surface to notify through
    };
    let Some(channel) = app.settings.notify_channel.clone() else {
        return; // no channel configured: the pump is deliberately quiet
    };
    let connected = status == VERIFY_CONNECTED;
    let severity = if connected {
        agentos_gateway::domain::Severity::Information
    } else {
        agentos_gateway::domain::Severity::Attention
    };
    let catalog = &app.catalog;
    let title = if connected {
        catalog.render("mcp.auth.linked.title", &[("server", &name)])
    } else {
        catalog.render(
            "mcp.auth.attention.title",
            &[("server", &name), ("status", &status)],
        )
    };
    let mut body = match tool_count {
        Some(count) => catalog.render("mcp.auth.body.tools", &[("count", &count)]),
        None => catalog.text("mcp.auth.body"),
    };
    if let Some(detail) = detail(catalog) {
        body = format!("{body} {detail}");
    }
    let message = agentos_gateway::domain::OutboundMessage {
        conversation: ConversationAddress {
            provider: MessageProvider::Discord,
            installation_id: app.settings.application_id.clone().unwrap_or_default(),
            scope_id: None,
            channel_id: channel,
            thread_id: None,
        },
        kind: agentos_gateway::domain::MessageKind::Notice,
        severity,
        title: Some(title),
        body,
        fields: Vec::new(),
        actions: Vec::new(),
        link: None,
        replaces: None,
        reply_to: None,
    };
    if let Err(error) = app.outbox.enqueue("mcp_auth", &message).await {
        tracing::warn!(%error, "mcp auth notification enqueue failed");
    }
}

/// Probe outcome with the reference health classification weeded out of
/// strings: `NeedsAuth` is a status, not a failure detail.
enum Probe {
    Connected(Option<Vec<String>>, Option<String>),
    Failed(String),
    NeedsAuth,
}

/// Connect a throwaway client and summarize the tool catalog. The client
/// is dropped (killed) at scope exit.
async fn probe_transport(
    name: &str,
    entry: &McpServerEntry,
    workspace: &std::path::Path,
    transport: &Transport,
) -> Probe {
    let oauth = match agentos::mcp_registration::oauth_runtime_for(name, entry, workspace) {
        Ok(oauth) => oauth,
        Err(e) => return Probe::Failed(e),
    };
    let connected = agentos_mcp::Client::connect_transport_with(transport, oauth).await;
    let (client, descriptors) = match connected {
        Ok(result) => result,
        Err(agentos_mcp::McpError::NeedsAuth) => return Probe::NeedsAuth,
        Err(other) => return Probe::Failed(other.to_string()),
    };
    let protocol = client
        .capabilities()
        .filter(|caps| !caps.protocol_version.is_empty())
        .map(|caps| caps.protocol_version);
    let tools: Vec<String> = descriptors
        .iter()
        .filter_map(|d| d.get("name").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect();
    Probe::Connected(Some(tools), protocol)
}

/// `/verify` failure outcome. Upstream text arrives through
/// [`McpDetail::upstream`], which strips URL paths and query strings:
/// expanded URLs may embed credentials, so only scheme and host survive.
fn failed_result(name: &str, detail: McpDetail, status: &str) -> ProbeResult {
    ProbeResult {
        name: name.to_owned(),
        status: status.to_owned(),
        checked_at_ms: agentos_team::now_ms(),
        detail,
        tool_count: None,
    }
}

/// `https://host.example/mcp?token=...` → `https://host.example` for the
/// scheme(s) the config declares; other text is untouched.
fn redact_url_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = ["http://", "https://"]
        .iter()
        .filter_map(|p| rest.find(p))
        .min()
    {
        let is_https = rest[idx..].starts_with("https://");
        let scheme_end = idx + if is_https { 8 } else { 7 };
        let after = &rest[scheme_end..];
        let authority_len = after.find('/').unwrap_or(after.len());
        // URL text runs to the next prose delimiter; the path and query
        // between the authority and that boundary are dropped.
        let drop_len = after.find([' ', '"', ')', ',']).unwrap_or(after.len());
        out.push_str(&rest[..idx]);
        out.push_str(&after[..authority_len.min(drop_len)]);
        rest = &after[drop_len..];
    }
    out.push_str(rest);
    out
}
