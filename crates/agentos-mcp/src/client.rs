//! JSON-RPC 2.0 MCP client with two transports.
//!
//! **stdio** (default; [`Client::connect`]): a child process speaking
//! newline-delimited JSON-RPC. Each request registers a one-shot channel
//! keyed by its id *before* the request is written to the server; a single
//! dedicated reader task owns the child's stdout and demultiplexes
//! responses to the waiting requests. Concurrent MCP tool calls from the
//! executor are therefore safe on one connection: a response always
//! resolves the request that owns its id, regardless of arrival order
//! (out-of-order replies included). Server notifications and responses
//! for abandoned ids (timed-out or cancelled callers) are traced and
//! dropped.
//!
//! **Streamable HTTP** ([`Client::connect_http`], MCP spec 2025-03-26
//! style): every request is a single POST of one JSON-RPC message to the
//! endpoint URL with `Accept: application/json, text/event-stream`. The
//! reply comes back in the POST response itself, either as an
//! `application/json` body or as a `text/event-stream` whose `data:`
//! events are parsed by hand (no SSE dependency) — the resolved event
//! carries the request's id again. No out-of-band GET stream is opened.
//! An `Mcp-Session-Id` header returned by the server (typically on
//! initialize) is captured and echoed on every subsequent request; a
//! `202 Accepted` / empty body is treated as notification-only.
//!
//! Requests carry the [`crate::REQUEST_TIMEOUT_MS`] deadline
//! ([`crate::TOOL_CALL_TIMEOUT_MS`] for `tools/call`), overridable
//! per client via [`Client::with_request_timeout`]. HTTP requests reuse
//! the same deadline (applied per request). A deadline expiry is an
//! explicit ambiguous-outcome signal (the server may or may not have
//! acted on the request), and any late reply is dropped. On stdio the
//! child is killed, because a wedged process cannot be told apart from a
//! slow one. On HTTP only that one POST is abandoned: the session stays
//! usable for every other call.
//!
//! **Recovery.** A dead connection (exited child, lost HTTP transport,
//! expired session) is rebuilt on the next request, under a bounded
//! exponential backoff between failed attempts. A request is re-sent
//! automatically only when the failure proves it never reached the server
//! ([`McpError::NotDelivered`]); read methods and tools declared read-only
//! additionally retry once after a lost connection. A timeout is never
//! retried. This is **not** an at-least-once (or at-most-once) contract;
//! callers needing stronger delivery semantics must deduplicate upstream.

use std::collections::HashMap;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Duration, Instant};

use crate::McpError;

/// Hard cap on a single (newline-terminated) line read from the server.
///
/// A hostile or flooded server cannot balloon client memory past roughly
/// this size per connection; exceeding it is a protocol error and tears
/// the connection down.
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Pauses before a refused connection is tried again. A server with a short
/// queue refuses some of several calls that come at once, and one refusal
/// must not count as a server that is down.
const CONNECT_PAUSES: [Duration; 3] = [
    Duration::from_millis(30),
    Duration::from_millis(120),
    Duration::from_millis(400),
];
/// First reconnect delay after a failed revive; doubles per failure.
const REVIVE_BACKOFF_BASE: Duration = Duration::from_secs(1);
/// Upper bound on the delay between reconnect attempts.
const REVIVE_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// TCP connect bound for the HTTP transport, so an unroutable host fails
/// as "not delivered" instead of consuming the whole request deadline.
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Leading text of a 401 [`McpError::Protocol`] detail.
pub(crate) const HTTP_401_PREFIX: &str = "http status 401";
/// Leading text of a JSON-RPC error reply's [`McpError::Protocol`] detail.
pub(crate) const SERVER_ERROR_PREFIX: &str = "server error:";

/// Delay before the next reconnect attempt after `failures` failed ones.
pub(crate) fn backoff_delay(failures: u32) -> Duration {
    let doubled =
        REVIVE_BACKOFF_BASE.saturating_mul(2u32.saturating_pow(failures.saturating_sub(1)));
    doubled.min(REVIVE_BACKOFF_MAX)
}

/// Whether one JSON-RPC method only reads server state.
fn is_read_method(method: &str) -> bool {
    matches!(
        method,
        "tools/list" | "resources/list" | "resources/read" | "prompts/list" | "prompts/get"
    )
}

/// A failed revive: when the next attempt is allowed and why the last failed.
struct ReviveBackoff {
    failures: u32,
    next_attempt: Instant,
    last_error: McpError,
}

/// Requests awaiting their response, keyed by JSON-RPC id.
type Pending = HashMap<u64, oneshot::Sender<Result<Value, McpError>>>;
type PendingMap = Arc<Mutex<Pending>>;

/// Which transport a connection uses.
///
/// Recorded on the client's [`ConnectionCapabilities`] snapshot so
/// callers (CLI, acceptance tests) can report configuration faithfully.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// Local child process over newline-delimited JSON-RPC.
    Stdio,
    /// Streamable HTTP (POST JSON-RPC to a single endpoint URL).
    Http,
}

/// stdio transport configuration (child process + environment).
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables handed to the server process.
    pub env: std::collections::HashMap<String, String>,
    /// Where it starts; `None` is the folder of this process.
    pub folder: Option<std::path::PathBuf>,
}

/// Streamable HTTP transport configuration.
#[derive(Debug, Clone, Default)]
pub struct HttpConfig {
    /// Server label used in qualified tool names (`mcp_<server>_<tool>`).
    pub name: String,
    /// Single MCP endpoint URL; every request POSTs here.
    pub url: String,
    /// Static request headers (e.g. auth), applied verbatim.
    pub headers: std::collections::HashMap<String, String>,
}

/// The transport variant selected for one server connection.
///
/// `McpServerConfig` stays intact for the stdio path; [`HttpConfig`]
/// carries the HTTP endpoint.
#[derive(Debug, Clone)]
pub enum Transport {
    Stdio(McpServerConfig),
    Http(HttpConfig),
}

/// Per-connect options for [`Client::connect_http`].
#[derive(Debug, Clone, Default)]
pub struct HttpOptions {
    /// Overrides the label used in qualified tool names; falls back to
    /// [`HttpConfig::name`] when unset.
    pub name: Option<String>,
    /// Extra request headers on top of [`HttpConfig::headers`].
    pub headers: std::collections::HashMap<String, String>,
    /// Overrides [`crate::REQUEST_TIMEOUT_MS`] for every request on this
    /// connection (equivalent to [`Client::with_request_timeout`]).
    pub request_timeout: Option<Duration>,
    /// OAuth session for `auth: "oauth"` HTTP servers: supplies and
    /// renews the bearer token per request.
    pub oauth: Option<Arc<crate::oauth::OAuthRuntime>>,
}

/// What the server declared about itself during the initialize handshake,
/// plus the transport-level session state.
///
/// Captured once per connection; [`Client::capabilities`] reads it
/// without cost after connect.
#[derive(Debug, Clone)]
pub struct ConnectionCapabilities {
    pub protocol_version: String,
    /// Raw server capability object (keys like `tools`, `resources`,
    /// `prompts` as declared by the server).
    pub capabilities: Value,
    pub server_name: String,
    pub server_version: String,
    /// How the server says its tools are meant to be used; empty when it
    /// says nothing.
    pub instructions: String,
    pub transport: TransportKind,
    /// Echoed `Mcp-Session-Id` (HTTP only; `None` on stdio and when the
    /// server does not issue sessions).
    pub session_id: Option<String>,
}

impl ConnectionCapabilities {
    /// Whether the server declared the named capability (a top-level key
    /// in its `capabilities` object, e.g. `resources`).
    pub fn has(&self, key: &str) -> bool {
        self.capabilities.get(key).is_some()
    }
}

/// Expands `${VAR}` references in a configuration string against the
/// process environment.
///
/// Returns `None` when *any* referenced variable is unset, so callers can
/// skip the whole server instead of handing a half-expanded value to the
/// OS. Plain text without `${…}` passes through unchanged.
pub fn expand_env_vars(value: &str) -> Option<String> {
    expand_with_lookup(value, &|var| std::env::var(var).ok())
}

/// Expansion core, parameterized over the variable lookup so tests can
/// exercise `${…}` handling without rebinding process environment
/// (process-wide and per-edition unsafe).
fn expand_with_lookup(value: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find('}') else {
            // Unterminated reference: refuse rather than guess.
            return None;
        };
        let var = &after_open[..end];
        if var.is_empty() {
            return None;
        }
        out.push_str(&lookup(var)?);
        rest = &after_open[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

impl McpServerConfig {
    /// Returns a copy with every `env` value expanded via
    /// [`expand_env_vars`]; `None` when any value references a missing
    /// variable (the decision to skip is made at the call site).
    pub fn expand_env(&self) -> Option<McpServerConfig> {
        let mut env = HashMap::with_capacity(self.env.len());
        for (key, value) in &self.env {
            env.insert(key.clone(), expand_env_vars(value)?);
        }
        Some(McpServerConfig {
            name: self.name.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            env,
            folder: self.folder.clone(),
        })
    }
}

/// HTTP transport state owned by an HTTP-mode [`Client`]. Clones cheaply
/// per request so no guard is held across an await point.
struct HttpConn {
    http: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
}

impl Clone for HttpConn {
    fn clone(&self) -> Self {
        Self {
            http: self.http.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
        }
    }
}

/// Something a server said without being asked.
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub method: String,
    pub params: Value,
}

pub type NoticeSender = tokio::sync::mpsc::UnboundedSender<Notice>;

pub struct Client {
    /// Who wants to hear what the server says unasked.
    notices: Option<NoticeSender>,
    /// stdio-only state; empty on HTTP connections.
    child: Arc<StdMutex<Option<Child>>>,
    /// Shared so a cancellation notice can still be written after the
    /// request future that owned the call was dropped.
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    /// Pending map of the current child. Each spawn gets its own, so a
    /// dying reader can only ever drain the requests sent to its own
    /// process, never ones already written to the replacement.
    pending: StdMutex<PendingMap>,
    reader: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    /// Monotonic across restarts: a late reply from a previous process can
    /// never resolve a request sent to the current one.
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    /// Current stdio spawn; a reader from an older spawn must not touch
    /// the connection state.
    spawn_generation: Arc<AtomicU64>,
    /// Successful handshakes so far; lets holders notice that the server
    /// was restarted and its tool catalog may have changed.
    epoch: AtomicU64,
    /// Set by [`Client::shutdown`]: an explicit close is never revived.
    shut_down: AtomicBool,
    /// Present while the most recent revive attempt failed.
    backoff: StdMutex<Option<ReviveBackoff>>,
    timeout_override_ms: AtomicU64,
    server_name: String,
    /// HTTP-only state; `None` on stdio connections. Interior-mutable:
    /// the lazy HTTP revive replaces the whole connection.
    http: StdRwLock<Option<HttpConn>>,
    /// Echoed `Mcp-Session-Id` (HTTP only): due back on every request,
    /// recorded per-connection not per-clone.
    session_id: StdMutex<Option<String>>,
    /// Server-side `initialize` snapshot; set once per spawn (replaced on
    /// a lazy stdio restart, see `spawn_spec`).
    capabilities: StdRwLock<Option<ConnectionCapabilities>>,
    /// Original spawn configuration for stdio connections: kept so a
    /// server process that dies can be restarted lazily on the next tool
    /// call (Claude Code-style lazy restart). `None` on HTTP connections.
    spawn_spec: Option<McpServerConfig>,
    /// Original HTTP configuration: kept so a dead session rebuilds
    /// lazily (token rotation included). `None` on stdio connections.
    http_spec: Option<HttpConfig>,
    /// OAuth session for HTTP servers (`auth: "oauth"` config): supplies
    /// and renews the bearer token. `None` = static headers only.
    oauth: Option<Arc<crate::oauth::OAuthRuntime>>,
    /// Serializes lazy restarts; also prevents concurrent restarts.
    restart: Mutex<()>,
}

impl Client {
    /// Spawns the server process and performs the MCP initialize handshake
    /// plus a `tools/list` discovery, making the client immediately usable.
    pub async fn connect(config: &McpServerConfig) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        Self::connect_stdio(config, None, None).await
    }

    /// [`Client::connect`] with a request deadline that already applies to
    /// the initialize handshake.
    async fn connect_stdio(
        config: &McpServerConfig,
        request_timeout: Option<Duration>,
        notices: Option<NoticeSender>,
    ) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        let client = Arc::new(Self {
            notices,
            child: Arc::new(StdMutex::new(None)),
            stdin: Arc::new(Mutex::new(None)),
            pending: StdMutex::new(Arc::new(Mutex::new(Pending::new()))),
            reader: StdMutex::new(None),
            next_id: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(true)),
            spawn_generation: Arc::new(AtomicU64::new(0)),
            epoch: AtomicU64::new(0),
            shut_down: AtomicBool::new(false),
            backoff: StdMutex::new(None),
            timeout_override_ms: AtomicU64::new(timeout_millis(request_timeout)),
            server_name: config.name.clone(),
            http: StdRwLock::new(None),
            session_id: StdMutex::new(None),
            capabilities: StdRwLock::new(None),
            restart: Mutex::new(()),
            spawn_spec: Some(config.clone()),
            http_spec: None,
            oauth: None,
        });

        client.spawn_stdio(config).await?;

        let tools = client.list_tools().await?;
        Ok((client, tools))
    }

    /// Spawns one stdio server from `spec`, wire it into this client
    /// (child, stdin, reader task), and completes the initialize
    /// handshake. Used by [`Client::connect`] initially and by the lazy
    /// restart path for a dead server.
    async fn spawn_stdio(&self, spec: &McpServerConfig) -> Result<(), McpError> {
        let mut command = tokio::process::Command::new(&spec.command);
        command
            .args(&spec.args)
            .env_clear()
            .envs(base_env())
            .envs(spec.env.clone())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());
        if let Some(folder) = &spec.folder {
            command.current_dir(folder);
        }

        let mut child = command
            .spawn()
            .map_err(|e| McpError::Spawn(format!("{}: {e}", spec.command)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Spawn("stdin not captured".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Spawn("stdout not captured".into()))?;

        // A restart replaces a dead reader task; abort the stale one so
        // it never parks on the old (dropped) stdout handle. Its generation
        // goes stale first, and it keeps its own pending map, so a reader
        // caught mid-shutdown cannot disturb the new connection.
        let generation = self.spawn_generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(stale) = self.reader.lock().expect("reader lock poisoned").take() {
            stale.abort();
        }
        let replaced = self
            .child
            .lock()
            .expect("child lock poisoned")
            .replace(child);
        if let Some(mut replaced) = replaced {
            let _ = replaced.start_kill();
        }
        *self.stdin.lock().await = Some(stdin);
        let pending: PendingMap = Arc::new(Mutex::new(Pending::new()));
        *self.pending.lock().expect("pending lock poisoned") = pending.clone();

        // The dedicated reader task owns the child's stdout for the whole
        // connection: it demultiplexes responses and shuts down when the
        // stream ends. Its handle is owned by the Client, so Drop (or an
        // explicit shutdown) can reap it — never detached.
        let reader = tokio::spawn(reader_task(
            stdout,
            pending,
            self.child.clone(),
            self.closed.clone(),
            self.spawn_generation.clone(),
            generation,
            self.notices.clone(),
        ));
        *self.reader.lock().expect("reader lock poisoned") = Some(reader);

        if let Err(e) = self.handshake().await {
            // A failed handshake leaves a half-connected client; flame it
            // out so no later caller sees a "connected" client without
            // capabilities (same contract as the initial connect).
            self.kill();
            return Err(e);
        }
        Ok(())
    }

    /// Opens the Streamable HTTP transport (MCP spec 2025-03-26 style):
    /// POSTs each JSON-RPC message to the endpoint URL and reads the reply
    /// from the POST response itself, supporting `application/json` bodies
    /// and hand-parsed `text/event-stream` replies. An `Mcp-Session-Id`
    /// header issued by the server is echoed on every subsequent request.
    /// An OAuth runtime (when given) supplies the bearer token per
    /// request and renews it transparently.
    pub async fn connect_http(
        config: &HttpConfig,
        options: HttpOptions,
    ) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        let oauth = options.oauth.clone();
        // The revive path rebuilds only from the stored config, so fold
        // the connect-time header overrides into it once, here.
        let mut config = config.clone();
        config.headers.extend(options.headers.clone());
        let client = Arc::new(Self {
            child: Arc::new(StdMutex::new(None)),
            stdin: Arc::new(Mutex::new(None)),
            pending: StdMutex::new(Arc::new(Mutex::new(Pending::new()))),
            reader: StdMutex::new(None),
            next_id: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(true)),
            spawn_generation: Arc::new(AtomicU64::new(0)),
            epoch: AtomicU64::new(0),
            notices: None,
            shut_down: AtomicBool::new(false),
            backoff: StdMutex::new(None),
            timeout_override_ms: AtomicU64::new(timeout_millis(options.request_timeout)),
            server_name: options
                .name
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| config.name.clone()),
            http: StdRwLock::new(None),
            session_id: StdMutex::new(None),
            capabilities: StdRwLock::new(None),
            restart: Mutex::new(()),
            spawn_spec: None,
            http_spec: Some(config.clone()),
            oauth,
        });

        client.spawn_http(&config).await?;
        let tools = client.list_tools().await?;
        Ok((client, tools))
    }

    /// (Re)builds the HTTP connection inside this client: reqwest handle,
    /// static headers, session state, and a fresh initialize handshake.
    /// Used by [`Client::connect_http`] initially and by the lazy revive
    /// path for a dead session.
    async fn spawn_http(&self, config: &HttpConfig) -> Result<(), McpError> {
        let http = reqwest::Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .build()
            .map_err(|e| McpError::Protocol(format!("http client: {e}")))?;
        let headers: Vec<(String, String)> = config
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        *self.http.write().expect("http lock") = Some(HttpConn {
            http,
            url: config.url.clone(),
            headers,
        });
        // A new handshake opens a new session: echoing the dead session's
        // id on initialize would make the server refuse it.
        *self.session_id.lock().expect("session lock poisoned") = None;
        if let Err(e) = self.handshake().await {
            self.kill();
            return Err(e);
        }
        Ok(())
    }

    /// Connects whichever transport the configuration selects, returning
    /// the connected client and the raw `tools/list` descriptors.
    pub async fn connect_transport(
        transport: &Transport,
    ) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        Self::connect_transport_with(transport, None).await
    }

    /// [`Client::connect_transport`] with an OAuth session attached (for
    /// `auth: "oauth"` HTTP servers); stdio ignores it.
    pub async fn connect_transport_with(
        transport: &Transport,
        oauth: Option<Arc<crate::oauth::OAuthRuntime>>,
    ) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        Self::connect_transport_configured(transport, oauth, None).await
    }

    /// [`Client::connect_transport_with`] plus the server's configured
    /// per-request deadline, applied from the handshake onward (and kept
    /// across reconnects). `None` keeps [`crate::REQUEST_TIMEOUT_MS`].
    pub async fn connect_transport_configured(
        transport: &Transport,
        oauth: Option<Arc<crate::oauth::OAuthRuntime>>,
        request_timeout: Option<Duration>,
    ) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        Self::connect_listening(transport, oauth, request_timeout, None).await
    }

    /// [`Client::connect_transport_configured`], with what the server says
    /// unasked going to `notices`, from its first moment on and also after a
    /// restart. Only a stdio server can say something unasked.
    pub async fn connect_listening(
        transport: &Transport,
        oauth: Option<Arc<crate::oauth::OAuthRuntime>>,
        request_timeout: Option<Duration>,
        notices: Option<NoticeSender>,
    ) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        match transport {
            Transport::Stdio(config) => Self::connect_stdio(config, request_timeout, notices).await,
            Transport::Http(config) => {
                Self::connect_http(
                    config,
                    HttpOptions {
                        oauth,
                        request_timeout,
                        ..HttpOptions::default()
                    },
                )
                .await
            }
        }
    }

    /// The MCP initialize handshake: captures the server's capability
    /// snapshot, then sends `notifications/initialized`. The connection
    /// opens for ordinary requests only once this has succeeded, so a
    /// concurrent caller waits on the restart lock instead of reaching a
    /// server that was never initialized.
    async fn handshake(&self) -> Result<(), McpError> {
        let result = self
            .dispatch(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "agentos", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .await?;
        let protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let server_info = result.get("serverInfo").cloned().unwrap_or(Value::Null);
        let caps = ConnectionCapabilities {
            protocol_version,
            capabilities: result.get("capabilities").cloned().unwrap_or(Value::Null),
            server_name: server_info
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            server_version: server_info
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            instructions: result
                .get("instructions")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned(),
            transport: if self.http.read().expect("http lock").is_some() {
                TransportKind::Http
            } else {
                TransportKind::Stdio
            },
            session_id: self
                .session_id
                .lock()
                .expect("session lock poisoned")
                .clone(),
        };
        *self
            .capabilities
            .write()
            .expect("capabilities lock poisoned") = Some(caps);

        self.notify("notifications/initialized", json!({})).await?;
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.closed.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Successful handshakes on this client so far. A change means the
    /// server was reconnected and its catalog should be listed again.
    pub fn connection_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Server name this client was configured with.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// The server's `initialize` snapshot, or `None` before the handshake
    /// completed (never once public construction is finished).
    pub fn capabilities(&self) -> Option<ConnectionCapabilities> {
        self.capabilities
            .read()
            .expect("capabilities lock poisoned")
            .clone()
    }

    /// Cheap liveness probe: true while no timeout/error has torn the
    /// connection down and the process is alive (stdio) / the session is
    /// usable (HTTP). Performs no I/O.
    pub fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    /// Overrides the per-request deadline for this client.
    ///
    /// The default is [`crate::REQUEST_TIMEOUT_MS`]; the override applies to
    /// every subsequent request on this connection (the initialize handshake
    /// in [`Client::connect`] already ran on the default).
    pub fn with_request_timeout(self: Arc<Self>, timeout: Duration) -> Arc<Self> {
        self.timeout_override_ms.store(
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        self
    }

    fn request_timeout(&self, method: &str) -> Duration {
        let override_ms = self.timeout_override_ms.load(Ordering::Relaxed);
        if override_ms > 0 {
            Duration::from_millis(override_ms)
        } else if method == "tools/call" {
            Duration::from_millis(crate::TOOL_CALL_TIMEOUT_MS)
        } else {
            Duration::from_millis(crate::REQUEST_TIMEOUT_MS)
        }
    }

    /// The deadline a `tools/call` runs under on this connection.
    pub fn tool_call_timeout(&self) -> Duration {
        self.request_timeout("tools/call")
    }

    /// `tools/list` returning the raw tool descriptors.
    pub async fn list_tools(&self) -> Result<Vec<Value>, McpError> {
        self.expect_capability("tools")?;
        let response = self.request("tools/list", json!({})).await?;
        let tools = response
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools)
    }

    /// `resources/list` returning the raw resource descriptors.
    ///
    /// Servers that do not declare the `resources` capability fail with
    /// [`McpError::CapabilityMissing`] — a polite, typed skip signal.
    pub async fn list_resources(&self) -> Result<Vec<Value>, McpError> {
        self.expect_capability("resources")?;
        let response = self.request("resources/list", json!({})).await?;
        let resources = response
            .get("resources")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(resources)
    }

    /// `resources/read` for one URI, returning the raw result object
    /// (usually `{"contents": [ … ]}`). Requires the `resources`
    /// capability.
    pub async fn read_resource(&self, uri: &str) -> Result<Value, McpError> {
        self.expect_capability("resources")?;
        self.request("resources/read", json!({ "uri": uri })).await
    }

    /// `prompts/list` returning the raw prompt descriptors. Requires the
    /// `prompts` capability.
    pub async fn list_prompts(&self) -> Result<Vec<Value>, McpError> {
        self.expect_capability("prompts")?;
        let response = self.request("prompts/list", json!({})).await?;
        let prompts = response
            .get("prompts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(prompts)
    }

    /// `prompts/get` for one named prompt with optional arguments,
    /// returning the raw result (usually `{"messages": [ … ]}`). Requires
    /// the `prompts` capability.
    pub async fn get_prompt(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.expect_capability("prompts")?;
        self.request(
            "prompts/get",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    /// Fails with the typed capability-missing error when the server did
    /// not declare `feature` during initialize.
    fn expect_capability(&self, feature: &str) -> Result<(), McpError> {
        match self.capabilities() {
            Some(caps) if caps.has(feature) => Ok(()),
            Some(_) => Err(McpError::CapabilityMissing(feature.to_owned())),
            None => Err(McpError::Closed),
        }
    }

    /// Sends a request and awaits the matching response id, over either
    /// transport. See the module docs for the timeout and retry contract.
    ///
    /// A dead connection is rebuilt lazily here, before the request runs:
    /// the next caller revives the server, matching the reference host
    /// behavior of restarting dead servers on the next tool call. A timeout
    /// that already killed a stdio process is not retried inside this call.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        self.request_with_retry(method, params, is_read_method(method))
            .await
    }

    /// One request plus at most one automatic re-send: always when the
    /// failure proves non-delivery, and after a lost connection only when
    /// the caller knows the request has no side effects.
    async fn request_with_retry(
        &self,
        method: &str,
        params: Value,
        read_only: bool,
    ) -> Result<Value, McpError> {
        self.ensure_alive().await?;
        match self.dispatch(method, params.clone()).await {
            Err(error)
                if matches!(error, McpError::NotDelivered(_))
                    || (read_only && matches!(error, McpError::Http(_) | McpError::Closed)) =>
            {
                tracing::info!(
                    target: "agentos_mcp",
                    server = %self.server_name,
                    method,
                    %error,
                    "reconnecting and re-sending the request once"
                );
                self.ensure_alive().await?;
                self.dispatch(method, params).await
            }
            other => other,
        }
    }

    /// Routes one request to the active transport, with no revive and no
    /// retry: the handshake calls this directly, because the connection is
    /// not open for ordinary requests until the handshake has finished.
    async fn dispatch(&self, method: &str, params: Value) -> Result<Value, McpError> {
        // Mode check without holding a cross-await guard: HttpConn is
        // cloned cheaply (reqwest clients are Arc-backed internally).
        let http = self
            .http
            .read()
            .expect("http lock")
            .as_ref()
            .map(HttpConn::clone);
        match http {
            Some(conn) => self.request_http(&conn, method, params).await,
            None => self.request_stdio(method, params).await,
        }
    }

    /// Restarts a dead connection before a new request: stdio respawns
    /// the child process, HTTP rebuilds the session (the OAuth token
    /// cache rides along). Under the restart lock another caller's
    /// in-flight restart may finish first; its success makes this a
    /// no-op. A failed restart arms a bounded backoff: calls inside the
    /// window fail fast with the last error instead of hammering the
    /// endpoint or stalling on it. A missing sign-in is exempt, so a token
    /// that has just arrived works on the very next call.
    async fn ensure_alive(&self) -> Result<(), McpError> {
        if !self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let _guard = self.restart.lock().await;
        if !self.closed.load(Ordering::SeqCst) {
            return Ok(()); // another caller's restart just succeeded
        }
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(McpError::Closed);
        }
        if let Some(wait) = self.backing_off() {
            return Err(wait);
        }
        match self.revive().await {
            Ok(()) => {
                *self.backoff.lock().expect("backoff lock poisoned") = None;
                Ok(())
            }
            Err(error) => {
                self.record_revive_failure(&error);
                Err(error)
            }
        }
    }

    /// The fail-fast error while the backoff window is open.
    fn backing_off(&self) -> Option<McpError> {
        let backoff = self.backoff.lock().expect("backoff lock poisoned");
        let backoff = backoff.as_ref()?;
        let remaining = backoff
            .next_attempt
            .checked_duration_since(Instant::now())?;
        Some(McpError::NotDelivered(format!(
            "reconnect paused for {}s after {} failed attempt(s); last error: {}",
            remaining.as_secs() + 1,
            backoff.failures,
            backoff.last_error
        )))
    }

    fn record_revive_failure(&self, error: &McpError) {
        if error.kind() == "needs_auth" {
            return;
        }
        let mut backoff = self.backoff.lock().expect("backoff lock poisoned");
        let failures = backoff.as_ref().map_or(0, |b| b.failures) + 1;
        let delay = backoff_delay(failures);
        tracing::warn!(
            target: "agentos_mcp",
            server = %self.server_name,
            failures,
            retry_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            %error,
            "mcp reconnect failed"
        );
        *backoff = Some(ReviveBackoff {
            failures,
            next_attempt: Instant::now() + delay,
            last_error: error.clone(),
        });
    }

    async fn revive(&self) -> Result<(), McpError> {
        if let Some(spec) = self.spawn_spec.clone() {
            tracing::info!(
                target: "agentos_mcp",
                server = %self.server_name,
                "stdio server not alive; restarting lazily before the next request"
            );
            return self.spawn_stdio(&spec).await;
        }
        if let Some(spec) = self.http_spec.clone() {
            tracing::info!(
                target: "agentos_mcp",
                server = %self.server_name,
                "http session not alive; restarting lazily before the next request"
            );
            return self.spawn_http(&spec).await;
        }
        Err(McpError::Closed)
    }

    /// stdio request path with the cancellation notice: a caller that
    /// drops this future before the reply tells the server to stop. A
    /// timeout needs no notice, it kills the child.
    async fn request_stdio(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut notice = CancelOnDrop::new(self, id, method);
        let result = self.request_stdio_with_id(id, method, params).await;
        notice.armed = false;
        result
    }

    /// Register a pending channel, write the line, await the reply through
    /// the multiplexer.
    async fn request_stdio_with_id(
        &self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let deadline = Instant::now() + self.request_timeout(method);

        // Register before writing: an instant reply must never race the
        // insert and be dropped by the reader.
        let (tx, rx) = oneshot::channel();
        let pending = self.pending.lock().expect("pending lock poisoned").clone();
        pending.lock().await.insert(id, tx);

        let write = async {
            let mut stdin = self.stdin.lock().await;
            match stdin.as_mut() {
                Some(stdin) => {
                    stdin.write_all(format!("{}\n", message).as_bytes()).await?;
                    stdin.flush().await
                }
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "stdin taken (connection killed)",
                )),
            }
        };
        let write_sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(write_sleep);
        let wrote = tokio::select! {
            result = write => result,
            _ = &mut write_sleep => {
                pending.lock().await.remove(&id);
                self.kill();
                return Err(McpError::Timeout);
            }
        };
        if let Err(e) = wrote {
            pending.lock().await.remove(&id);
            // A write failure means the pipe is broken and the child gone:
            // no complete line reached it, so the request was not delivered.
            self.kill();
            return Err(McpError::NotDelivered(format!("write failed: {e}")));
        }

        let reply_sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(reply_sleep);
        tokio::select! {
            reply = rx => match reply {
                Ok(Ok(result)) => Ok(result),
                Ok(Err(e)) => Err(e),
                // Reader gone without draining (e.g. connection killed): the
                // call failed without an outcome; the child is dead already.
                Err(_channel_closed) => Err(McpError::Closed),
            },
            _ = &mut reply_sleep => {
                // Ambiguous outcome — the server may have acted already. No
                // at-least-once claim is made; killing the child is the
                // conservative, recoverable choice.
                pending.lock().await.remove(&id);
                self.kill();
                Err(McpError::Timeout)
            }
        }
    }

    /// HTTP request path: one POST carrying exactly one JSON-RPC request;
    /// the reply arrives in the POST response itself — an
    /// `application/json` body, or a `text/event-stream` whose authored
    /// event carries the same id; or `202`/empty meaning the server treats
    /// this turn as notification-only.
    async fn request_http(
        &self,
        conn: &HttpConn,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        // A dropped future or an expired deadline abandons only this POST;
        // the server keeps working unless it is told to stop.
        let mut notice = CancelOnDrop::new(self, id, method);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let result = self.request_http_message(conn, id, method, message).await;
        notice.armed &= matches!(result, Err(McpError::Timeout));
        result
    }

    async fn request_http_message(
        &self,
        conn: &HttpConn,
        id: u64,
        method: &str,
        message: Value,
    ) -> Result<Value, McpError> {
        // The whole send+decode is bounded by the same per-request deadline
        // as stdio. Expiry abandons this POST only (dropping the future
        // closes just its own stream): one slow call says nothing about the
        // session, so calls in flight and later calls keep using it.
        let work = self.exchange_http_with_retry(conn, id, message);
        match tokio::time::timeout(self.request_timeout(method), work).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e @ (McpError::Http(_) | McpError::NotDelivered(_)))) => {
                // The transport or the session is gone: the next request
                // opens a fresh session through the backoff-guarded revive.
                self.mark_closed();
                Err(e)
            }
            Ok(Err(e)) => Err(e),
            Err(_elapsed) => Err(McpError::Timeout),
        }
    }

    /// POST with the OAuth renewal rule attached: one transparent
    /// refresh-and-retry on 401 (the reference host's bearer begets a
    /// refresh, never a second interactive prompt); NeedsAuth when the
    /// renewal is refused or the fresh token is rejected too. A 401 means
    /// the server refused the request before acting on it, so re-sending
    /// is safe for any method.
    async fn exchange_http_with_retry(
        &self,
        conn: &HttpConn,
        id: u64,
        message: Value,
    ) -> Result<Value, McpError> {
        let token_generation = self.oauth.as_ref().map(|oauth| oauth.generation());
        let first = self.exchange_http(conn, id, message.clone()).await;
        match first {
            Err(McpError::Protocol(detail)) if detail.starts_with(HTTP_401_PREFIX) => {
                let (Some(oauth), Some(seen)) = (&self.oauth, token_generation) else {
                    return Err(McpError::Protocol(format!(
                        "{HTTP_401_PREFIX} from MCP endpoint; the server requires \
                         authentication (configure `auth` or headers)"
                    )));
                };
                oauth.refresh_after(seen).await.map_err(not_delivered)?;
                // Once, with the fresh token.
                match self.exchange_http(conn, id, message).await {
                    Err(McpError::Protocol(detail)) if detail.starts_with(HTTP_401_PREFIX) => {
                        Err(McpError::NeedsAuth)
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    /// Performs the POST and decodes the reply body for `id`.
    ///
    /// Transport-level failures map to [`McpError::NotDelivered`] when the
    /// connection was never established and to [`McpError::Http`] once the
    /// request may have gone out; protocol-level findings (bad status, bad
    /// envelope, server error) map to [`McpError::Protocol`] /
    /// [`McpError::Json`] and do not tear down the connection. A 404 on an
    /// established session is the spec's "session expired" signal.
    async fn exchange_http(
        &self,
        conn: &HttpConn,
        id: u64,
        message: Value,
    ) -> Result<Value, McpError> {
        let request = self
            .build_http_post(conn, &message)
            .await
            .map_err(not_delivered)?;
        let had_session = self
            .session_id
            .lock()
            .expect("session lock poisoned")
            .is_some();
        let mut pauses = CONNECT_PAUSES.iter();
        let sent = loop {
            let Some(again) = request.try_clone() else {
                break request.send().await;
            };
            match (again.send().await, pauses.next()) {
                // A connection that timed out has waited long enough.
                (Err(e), Some(pause)) if e.is_connect() && !e.is_timeout() => {
                    tokio::time::sleep(*pause).await;
                }
                (sent, _) => break sent,
            }
        };
        let mut response = sent.map_err(|e| {
            if e.is_connect() {
                McpError::NotDelivered(format!("http connect failed: {e}"))
            } else {
                McpError::Http(format!("http request failed: {e}"))
            }
        })?;
        if had_session && response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(McpError::NotDelivered(
                "the server no longer recognizes this session (http status 404)".to_owned(),
            ));
        }
        if let Some(session) = response
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
        {
            // Session rotation is legal on long-lived connections: the
            // captured value applies to every later request. Stored on
            // the client (conn is a per-request clone).
            *self.session_id.lock().expect("session lock poisoned") = Some(session);
        }
        let status = response.status();
        let content_type = response
            .headers()
            .get("Content-Type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        // Status first: an error reply with an empty body must never read
        // as a successful call with an empty result.
        if !status.is_success() {
            return Err(McpError::Protocol(format!(
                "http status {status} from MCP endpoint"
            )));
        }

        if content_type.starts_with("text/event-stream") {
            return self.read_sse_response(id, &mut response).await;
        }

        let bytes = read_bounded_body(&mut response, MAX_LINE_BYTES).await?;
        if bytes.is_empty() {
            return Err(McpError::Protocol(format!(
                "http status {status} carried no JSON-RPC response for id {id}"
            )));
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|e| McpError::Json(format!("top-level decode: {e}")))?;
        resolve_jsonrpc(value, id).unwrap_or_else(|| {
            Err(McpError::Protocol(format!(
                "http body carried no JSON-RPC 2.0 response for id {id}"
            )))
        })
    }

    /// Parses SSE from the POST response body by hand (no SSE dependency):
    /// event boundaries are `\n\n` (or `\r\n\r\n`), and the first `data:`
    /// payload resolving to a JSON-RPC 2.0 envelope for `id` wins.
    /// Interleaved notifications and unparseable events are traced and
    /// skipped; running past the byte cap or dying before any authored
    /// reply is a protocol error.
    async fn read_sse_response(
        &self,
        id: u64,
        response: &mut reqwest::Response,
    ) -> Result<Value, McpError> {
        let mut buf: Vec<u8> = Vec::new();
        let mut aborted: Option<McpError> = None;
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(e) => {
                    aborted = Some(McpError::Http(format!("http stream read: {e}")));
                    break;
                }
            };
            buf.extend_from_slice(&chunk);
            if buf.len() > MAX_LINE_BYTES {
                aborted = Some(McpError::Protocol(format!(
                    "sse stream exceeds the {MAX_LINE_BYTES} byte cap"
                )));
                break;
            }
            while let Some(end) = event_end(&buf) {
                let event: Vec<u8> = buf.drain(..end).collect();
                if let Some(reply) = sse_event_reply(&event, id) {
                    match reply {
                        Ok(value) => return Ok(value),
                        Err(e) => {
                            aborted = Some(e);
                            break;
                        }
                    }
                }
            }
            if aborted.is_some() {
                break;
            }
        }
        match aborted {
            Some(e) => Err(e),
            None => match sse_event_reply(&buf, id) {
                Some(Ok(value)) => Ok(value),
                _ => Err(McpError::Protocol(format!(
                    "event stream ended without a response for id {id}"
                ))),
            },
        }
    }

    /// Sends a notification (no id, no response expected).
    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let http = self
            .http
            .read()
            .expect("http lock")
            .as_ref()
            .map(HttpConn::clone);
        match http {
            Some(conn) => {
                let request = self.build_http_post(&conn, &message).await?;
                let response = request
                    .send()
                    .await
                    .map_err(|e| McpError::Http(format!("http request failed: {e}")))?;
                if response.status().is_success() {
                    // 202 / empty / json — notifications expect no reply.
                    Ok(())
                } else {
                    Err(McpError::Protocol(format!(
                        "http status {} for notification",
                        response.status()
                    )))
                }
            }
            None => {
                let write = async {
                    let mut stdin = self.stdin.lock().await;
                    match stdin.as_mut() {
                        Some(stdin) => {
                            stdin.write_all(format!("{}\n", message).as_bytes()).await?;
                            stdin.flush().await
                        }
                        None => Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "stdin taken (connection killed)",
                        )),
                    }
                };
                match write.await {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        // Broken pipe: tear down for fail-fast on later
                        // calls, mirroring the request path.
                        self.kill();
                        Err(McpError::Protocol(format!("write failed: {e}")))
                    }
                }
            }
        }
    }

    /// Assembles a POST with the transport's static headers, the OAuth
    /// bearer (when this session has one), and the captured session id.
    /// `bearer()` hair-pins: an OAuth server without a signed-in user
    /// answers [`McpError::NeedsAuth`], no silent unauthenticated call.
    async fn build_http_post(
        &self,
        conn: &HttpConn,
        body: &Value,
    ) -> Result<reqwest::RequestBuilder, McpError> {
        let session = self
            .session_id
            .lock()
            .expect("session lock poisoned")
            .clone();
        build_post(conn, self.oauth.as_deref(), session, body).await
    }

    /// Tells the server to stop working on request `id` (MCP
    /// `notifications/cancelled`). Best effort and fire-and-forget: it runs
    /// from a drop path, so it spawns the send and never waits for it.
    fn send_cancelled(&self, id: u64) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let message = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {
                "requestId": id,
                "reason": "the client stopped waiting for this request",
            },
        });
        let http = self
            .http
            .read()
            .expect("http lock")
            .as_ref()
            .map(HttpConn::clone);
        match http {
            Some(conn) => {
                let oauth = self.oauth.clone();
                let session = self
                    .session_id
                    .lock()
                    .expect("session lock poisoned")
                    .clone();
                runtime.spawn(async move {
                    if let Ok(request) =
                        build_post(&conn, oauth.as_deref(), session, &message).await
                    {
                        let _ = request.send().await;
                    }
                });
            }
            None => {
                let stdin = self.stdin.clone();
                runtime.spawn(async move {
                    if let Some(stdin) = stdin.lock().await.as_mut() {
                        let _ = stdin.write_all(format!("{message}\n").as_bytes()).await;
                        let _ = stdin.flush().await;
                    }
                });
            }
        }
    }

    /// Best-effort SIGKILL of the server child, safe to call repeatedly.
    ///
    /// Also marks the connection closed so later requests fail fast with
    /// [`McpError::Closed`] instead of hanging on a dead pipe. Drop paths
    /// use this with no awaiting; `take()` makes double-kill impossible.
    fn kill(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.mark_closed();
        if let Some(mut child) = self.child.lock().expect("child lock poisoned").take() {
            let _ = child.start_kill();
        }
    }

    /// Marks an HTTP connection unusable (transport error, dead session).
    /// There is no child to kill; liveness reporting flips off immediately.
    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Invokes one tool on the server, returning the `result` object. A
    /// tool may have side effects, so it is re-sent only on proof that the
    /// first attempt never reached the server.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request_with_retry(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
            false,
        )
        .await
    }

    /// [`Client::call_tool`] for a tool the server declares read-only
    /// (`annotations.readOnlyHint`): also re-sent once after a lost
    /// connection. Timeouts are still not retried.
    pub async fn call_read_only_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<Value, McpError> {
        self.request_with_retry(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
            true,
        )
        .await
    }

    /// Shuts the connection down (best effort); later requests fail with
    /// [`McpError::Closed`] instead of reviving it.
    ///
    /// stdio: kill the child first, then await the reader so its stdout EOF
    /// path drains and retires any still-pending replies; never hold a lock
    /// across an await point. HTTP: everything is already request-scoped;
    /// only the closed flag flips.
    pub async fn shutdown(self: Arc<Self>) {
        self.shut_down.store(true, Ordering::SeqCst);
        self.mark_closed();
        let child = self.child.lock().expect("child lock poisoned").take();
        if let Some(mut child) = child {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        let reader = self.reader.lock().expect("reader lock poisoned").take();
        if let Some(reader) = reader {
            let _ = reader.await;
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // No awaits on the drop path (`start_kill` is sync). Kill first:
        // the reader then exits on the child's stdout EOF, and is aborted
        // below in case it was still parked inside a read. `take()` makes
        // double-kill (Drop racing a timeout/shutdown kill) impossible.
        self.mark_closed();
        if let Some(mut child) = self.child.lock().expect("child lock poisoned").take() {
            let _ = child.start_kill();
        }
        if let Some(handle) = self.reader.lock().expect("reader lock poisoned").take() {
            handle.abort();
        }
    }
}

/// The stored deadline for an optional override (`0` = the default).
/// Assembles a POST with the transport's static headers, the OAuth bearer
/// (when the connection has one), and the captured session id.
async fn build_post(
    conn: &HttpConn,
    oauth: Option<&crate::oauth::OAuthRuntime>,
    session: Option<String>,
    body: &Value,
) -> Result<reqwest::RequestBuilder, McpError> {
    let mut request = conn
        .http
        .post(&conn.url)
        .header("Accept", "application/json, text/event-stream");
    for (key, value) in &conn.headers {
        request = request.header(key.as_str(), value.as_str());
    }
    if let Some(oauth) = oauth {
        let token = oauth.bearer().await?;
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let request = match session {
        Some(session) => request.header("Mcp-Session-Id", session),
        None => request,
    };
    Ok(request.json(body))
}

/// Sends `notifications/cancelled` for its request when dropped while
/// armed, that is when the caller stopped waiting before the reply came
/// (the executor or the tool adapter dropped the call on cancel or
/// timeout). The spec forbids cancelling `initialize`, so that request is
/// never armed.
struct CancelOnDrop<'a> {
    client: &'a Client,
    id: u64,
    armed: bool,
}

impl<'a> CancelOnDrop<'a> {
    fn new(client: &'a Client, id: u64, method: &str) -> Self {
        Self {
            client,
            id,
            armed: method != "initialize",
        }
    }
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.client.send_cancelled(self.id);
        }
    }
}

fn timeout_millis(timeout: Option<Duration>) -> u64 {
    timeout.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A failure that happened before the request was sent. Authentication
/// outcomes stay typed; anything else proves non-delivery.
fn not_delivered(error: McpError) -> McpError {
    match error {
        McpError::Http(detail) => McpError::NotDelivered(detail),
        other => other,
    }
}

/// Reads the (non-SSE) response body under a byte cap, without letting a
/// hostile upstream balloon memory.
async fn read_bounded_body(
    response: &mut reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, McpError> {
    let mut out = Vec::new();
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|e| McpError::Http(format!("http body read: {e}")))?;
        let Some(chunk) = chunk else { break };
        let total = out.len() + chunk.len();
        if total > cap {
            return Err(McpError::Protocol(format!(
                "http body exceeds the {cap} byte cap"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Resolves a decoded JSON-RPC envelope to the outcome for `id`.
///
/// `None` = the envelope is not a JSON-RPC 2.0 response for this id.
fn resolve_jsonrpc(value: Value, id: u64) -> Option<Result<Value, McpError>> {
    if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || value.get("id").and_then(Value::as_u64) != Some(id)
    {
        return None;
    }
    if let Some(error) = value.get("error") {
        return Some(Err(server_error(error)));
    }
    Some(Ok(value.get("result").cloned().unwrap_or(Value::Null)))
}

/// A JSON-RPC error reply: the server answered and refused.
fn server_error(error: &Value) -> McpError {
    McpError::Protocol(format!("{SERVER_ERROR_PREFIX} {error}"))
}

/// Index just past an SSE event separator (`\n\n` or `\r\n\r\n`), if one
/// is buffered.
fn event_end(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some(i + 2);
        }
        if buf[i] == b'\r'
            && buf[i + 1] == b'\n'
            && i + 3 < buf.len()
            && buf[i + 2] == b'\r'
            && buf[i + 3] == b'\n'
        {
            return Some(i + 4);
        }
        i += 1;
    }
    None
}

/// Decodes one SSE event's data into the JSON-RPC outcome for `id`.
///
/// `None` = "not resolved by this event": either it had no data, its JSON
/// was unparseable (traced, skipped), or it was an interleaved
/// notification / unrelated envelope. A matching envelope resolves the
/// request with the result or the server error.
fn sse_event_reply(event_bytes: &[u8], id: u64) -> Option<Result<Value, McpError>> {
    let text = String::from_utf8_lossy(event_bytes);
    let mut data = String::new();
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
        // `event:` / `id:` / `:` comment lines carry nothing we need here.
    }
    if data.is_empty() {
        return None;
    }
    let value: Value = match serde_json::from_str(&data) {
        Ok(value) => value,
        Err(e) => {
            tracing::trace!(target: "agentos_mcp", "dropping unparseable sse data: {e}");
            return None;
        }
    };
    if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        tracing::trace!(target: "agentos_mcp", "dropping non-jsonrpc-2.0 sse event");
        return None;
    }
    let event_id = value.get("id").and_then(Value::as_u64);
    match event_id {
        Some(matched_id) if matched_id == id => Some(if let Some(error) = value.get("error") {
            Err(server_error(error))
        } else {
            Ok(value.get("result").cloned().unwrap_or(Value::Null))
        }),
        _ => {
            // Notification (no id) or a response for another turn: skipped.
            tracing::trace!(target: "agentos_mcp", "skipping sse event without matching id");
            None
        }
    }
}

/// Demultiplexes one server line into the pending map.
///
/// Notifications and unknown/abandoned ids are traced and dropped; a valid
/// id resolves exactly one waiting request with the result (or server
/// error). Parse failures are traced and dropped: they speak *about* a line,
/// not the connection, and the connection stays alive for later responses.
async fn demux(line: &[u8], pending: &PendingMap, notices: Option<&NoticeSender>) {
    let value: Value = match serde_json::from_slice(line) {
        Ok(value) => value,
        Err(e) => {
            tracing::trace!(target: "agentos_mcp", "dropping unparseable server line: {e}");
            return;
        }
    };
    if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        tracing::trace!(target: "agentos_mcp", "dropping non-jsonrpc-2.0 server line");
        return;
    }
    let Some(id) = value.get("id").and_then(Value::as_u64) else {
        // Server notification (no id): nothing pending to resolve.
        let method = value.get("method").and_then(Value::as_str);
        match (notices, method, value.get("id")) {
            (Some(notices), Some(method), None) => {
                let params = value.get("params").cloned().unwrap_or(Value::Null);
                let _ = notices.send(Notice {
                    method: method.to_owned(),
                    params,
                });
            }
            _ => {
                tracing::trace!(target: "agentos_mcp", "dropping server notification without id")
            }
        }
        return;
    };
    let sender = pending.lock().await.remove(&id);
    match sender {
        Some(sender) => {
            let reply = if let Some(error) = value.get("error") {
                Err(server_error(error))
            } else {
                Ok(value.get("result").cloned().unwrap_or(Value::Null))
            };
            if sender.send(reply).is_err() {
                tracing::trace!(target: "agentos_mcp", id, "response arrived after caller gave up");
            }
        }
        None => {
            tracing::trace!(target: "agentos_mcp", id, "dropping response for unknown/abandoned id");
        }
    }
}

/// Reads one newline-terminated line from the reader, capping the buffered
/// bytes at [`MAX_LINE_BYTES`].
///
/// Returns the byte count; `Ok(0)` means EOF at a line start. Oversized
/// lines fail as a protocol error *without* buffering the excess, so a
/// flooding server cannot balloon memory. Partial UTF-8 sequences split
/// across internal buffer refills are preserved and decoded lossily at the
/// line end.
async fn read_limited_line(
    reader: &mut BufReader<ChildStdout>,
    out: &mut Vec<u8>,
) -> Result<usize, McpError> {
    let cap_error = |total: usize| {
        McpError::Protocol(format!(
            "server line exceeds the {MAX_LINE_BYTES} byte cap (already buffered {total})"
        ))
    };
    out.clear();
    let mut total = 0usize;
    loop {
        let (used, done, consumed) = {
            let chunk = reader
                .fill_buf()
                .await
                .map_err(|e| McpError::Protocol(format!("read failed: {e}")))?;
            if chunk.is_empty() {
                return Ok(total);
            }
            if let Some(newline) = chunk.iter().position(|&b| b == b'\n') {
                if total + newline > MAX_LINE_BYTES {
                    return Err(cap_error(total));
                }
                out.extend_from_slice(&chunk[..newline]);
                (newline, true, newline + 1)
            } else {
                if total + chunk.len() > MAX_LINE_BYTES {
                    return Err(cap_error(total));
                }
                out.extend_from_slice(chunk);
                (chunk.len(), false, chunk.len())
            }
        };
        reader.consume(consumed);
        total += used;
        if done {
            return Ok(total);
        }
    }
}

/// Single owner of the child's stdout for the connection's lifetime.
///
/// Demultiplexes responses to pending requests; on stream end (child exit,
/// closed pipe) or an unrecoverable protocol failure it kills the child,
/// flags the connection closed, and drains every still-pending request so
/// their callers fail promptly instead of waiting out their deadlines.
///
/// `generation` identifies the spawn this reader belongs to: once a newer
/// spawn exists, this reader leaves the shared connection state alone and
/// only retires the requests of its own (already replaced) process.
async fn reader_task(
    stdout: ChildStdout,
    pending: PendingMap,
    child: Arc<StdMutex<Option<Child>>>,
    closed: Arc<AtomicBool>,
    current_generation: Arc<AtomicU64>,
    generation: u64,
    notices: Option<NoticeSender>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let is_current = || current_generation.load(Ordering::SeqCst) == generation;
    let failure;
    loop {
        match read_limited_line(&mut reader, &mut line).await {
            Ok(0) => {
                failure = None;
                break;
            }
            Ok(_) => demux(&line, &pending, notices.as_ref()).await,
            Err(e) => {
                // Cap exceeded or read failed — the stream is untrusted or
                // broken; the connection cannot continue meaningfully.
                if is_current() {
                    kill_child(&child, &closed);
                }
                failure = Some(e);
                break;
            }
        }
    }
    if is_current() {
        closed.store(true, Ordering::SeqCst);
    }
    let drain_error = failure.unwrap_or(McpError::Closed);
    let mut pending = pending.lock().await;
    for (_, sender) in pending.drain() {
        let _ = sender.send(Err(drain_error.clone()));
    }
}

/// Kills the child and flags the connection closed (no double-kill possible).
fn kill_child(child: &Arc<StdMutex<Option<Child>>>, closed: &AtomicBool) {
    closed.store(true, Ordering::SeqCst);
    if let Some(mut child) = child.lock().expect("child lock poisoned").take() {
        let _ = child.start_kill();
    }
}

/// Minimal environment inheritance for spawned MCP servers.
fn base_env() -> Vec<(String, String)> {
    ["PATH", "HOME", "TMPDIR", "LANG"]
        .iter()
        .filter_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| ((*key).to_owned(), value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |var: &str| {
            vars.iter()
                .find(|(name, _)| *name == var)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn expand_env_vars_passes_plain_text_through() {
        assert_eq!(expand_env_vars("plain"), Some("plain".into()));
        assert_eq!(expand_env_vars(""), Some(String::new()));
    }

    #[test]
    fn expand_env_vars_expands_present_variables() {
        let expand = |v: &str| expand_with_lookup(v, &lookup(&[("AGENTOS_TEST_VAR_X", "value-x")]));
        assert_eq!(expand("a${AGENTOS_TEST_VAR_X}b"), Some("avalue-xb".into()));
        assert_eq!(expand("${AGENTOS_TEST_VAR_X}"), Some("value-x".into()));
    }

    #[test]
    fn expand_env_vars_returns_none_for_missing_variables() {
        let expand = |v: &str| expand_with_lookup(v, &lookup(&[("SET_Y", "y")]));
        assert_eq!(expand("${MISSING_ZZ}"), None);
        assert_eq!(expand("${SET_Y}-${MISSING_ZZ}"), None);
    }

    #[test]
    fn expand_env_vars_rejects_unterminated_references() {
        let expand = |v: &str| expand_with_lookup(v, &lookup(&[("SET_Z", "z")]));
        assert_eq!(expand("${SET_Z"), None);
        assert_eq!(expand("${}"), None);
    }

    #[test]
    fn expand_env_is_neutral_for_fully_present_variables() {
        let vars = lookup(&[("AGENTOS_TEST_VAR_ENV_OK", "ok"), ("OTHER", "second")]);
        let config = McpServerConfig {
            name: "s".into(),
            command: "cmd".into(),
            args: vec![],
            env: [
                ("K".to_string(), "${AGENTOS_TEST_VAR_ENV_OK}".into()),
                ("L".to_string(), "${OTHER}".into()),
            ]
            .into_iter()
            .collect(),
            folder: None,
        };
        let expanded = expand_with_lookup(&config.env["K"], &vars).expect("all vars present");
        assert_eq!(expanded, "ok");
        assert_eq!(
            expand_with_lookup(&config.env["L"], &vars).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn event_end_finds_both_separator_shapes() {
        assert_eq!(event_end(b"ab\n\ncd"), Some(4));
        assert_eq!(event_end(b"ab\r\n\r\ncd"), Some(6));
        assert_eq!(event_end(b"ab\ncd"), None);
        assert_eq!(event_end(b"ab"), None);
    }
}
