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
//! Requests carry the [`crate::REQUEST_TIMEOUT_MS`] deadline, overridable
//! per client via [`Client::with_request_timeout`]. HTTP requests reuse
//! the same deadline (applied per request). A deadline expiry is an
//! explicit ambiguous-outcome signal — the server may or may not have
//! acted on the request — so the child process is killed (stdio) / the
//! connection is flagged closed (HTTP) and any late reply is dropped.
//! This is **not** an at-least-once (or at-most-once) contract; callers
//! needing stronger delivery semantics must deduplicate upstream.

use std::collections::HashMap;
use std::sync::OnceLock;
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
        })
    }
}

/// HTTP transport state owned by an HTTP-mode [`Client`].
struct HttpConn {
    http: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    session_id: StdMutex<Option<String>>,
}

pub struct Client {
    /// stdio-only state; empty on HTTP connections.
    child: Arc<StdMutex<Option<Child>>>,
    stdin: Mutex<Option<ChildStdin>>,
    pending: PendingMap,
    reader: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    timeout_override_ms: AtomicU64,
    server_name: String,
    /// HTTP-only state; `None` on stdio connections.
    http: Option<HttpConn>,
    /// Server-side `initialize` snapshot, set exactly once per connection.
    capabilities: OnceLock<ConnectionCapabilities>,
}

impl Client {
    /// Spawns the server process and performs the MCP initialize handshake
    /// plus a `tools/list` discovery, making the client immediately usable.
    pub async fn connect(config: &McpServerConfig) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        let mut command = tokio::process::Command::new(&config.command);
        command
            .args(&config.args)
            .env_clear()
            .envs(base_env())
            .envs(config.env.clone())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit());

        let mut child = command
            .spawn()
            .map_err(|e| McpError::Spawn(format!("{}: {e}", config.command)))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Spawn("stdin not captured".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Spawn("stdout not captured".into()))?;

        let client = Arc::new(Self {
            child: Arc::new(StdMutex::new(Some(child))),
            stdin: Mutex::new(Some(stdin)),
            pending: Arc::new(Mutex::new(Pending::new())),
            reader: StdMutex::new(None),
            next_id: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
            timeout_override_ms: AtomicU64::new(0),
            server_name: config.name.clone(),
            http: None,
            capabilities: OnceLock::new(),
        });

        // The dedicated reader task owns the child's stdout for the whole
        // connection: it demultiplexes responses and shuts down when the
        // stream ends. Its handle is owned by the Client, so Drop (or an
        // explicit shutdown) can reap it — never detached.
        let reader = tokio::spawn(reader_task(
            stdout,
            client.pending.clone(),
            client.child.clone(),
            client.closed.clone(),
        ));
        *client.reader.lock().expect("reader lock poisoned") = Some(reader);

        client
            .handshake()
            .await
            .map_err(|e| Self::kill_on_handshake_failure(client.clone(), e))?;

        let tools = client.list_tools().await?;
        Ok((client, tools))
    }

    /// Opens the Streamable HTTP transport (MCP spec 2025-03-26 style):
    /// POSTs each JSON-RPC message to the endpoint URL and reads the reply
    /// from the POST response itself, supporting `application/json` bodies
    /// and hand-parsed `text/event-stream` replies. An `Mcp-Session-Id`
    /// header issued by the server is echoed on every subsequent request.
    pub async fn connect_http(
        config: &HttpConfig,
        options: HttpOptions,
    ) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| McpError::Protocol(format!("http client: {e}")))?;
        let mut headers: Vec<(String, String)> = config
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        headers.extend(options.headers);
        let name = options.name.clone().unwrap_or_else(|| config.name.clone());
        let server_name = if name.is_empty() {
            "http".to_owned()
        } else {
            name
        };

        let client = Arc::new(Self {
            child: Arc::new(StdMutex::new(None)),
            stdin: Mutex::new(None),
            pending: Arc::new(Mutex::new(Pending::new())),
            reader: StdMutex::new(None),
            next_id: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
            timeout_override_ms: AtomicU64::new(match options.request_timeout {
                Some(d) => u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
                None => 0,
            }),
            server_name,
            http: Some(HttpConn {
                http,
                url: config.url.clone(),
                headers,
                session_id: StdMutex::new(None),
            }),
            capabilities: OnceLock::new(),
        });

        client
            .handshake()
            .await
            .map_err(|e| Self::kill_on_handshake_failure(client.clone(), e))?;

        let tools = client.list_tools().await?;
        Ok((client, tools))
    }

    /// Connects whichever transport the configuration selects, returning
    /// the connected client and the raw `tools/list` descriptors.
    pub async fn connect_transport(
        transport: &Transport,
    ) -> Result<(Arc<Client>, Vec<Value>), McpError> {
        match transport {
            Transport::Stdio(config) => Self::connect(config).await,
            Transport::Http(config) => Self::connect_http(config, HttpOptions::default()).await,
        }
    }

    /// The MCP initialize handshake: captures the server's capability
    /// snapshot, then sends `notifications/initialized`.
    async fn handshake(self: &Arc<Self>) -> Result<(), McpError> {
        let result = self
            .request(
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
            transport: if self.http.is_some() {
                TransportKind::Http
            } else {
                TransportKind::Stdio
            },
            session_id: self.http.as_ref().and_then(|conn| {
                conn.session_id
                    .lock()
                    .expect("session lock poisoned")
                    .clone()
            }),
        };
        let _ = self.capabilities.set(caps);

        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    /// A failed handshake leaves a half-connected client; flame it out so
    /// no later caller sees a "connected" client without capabilities.
    /// (The `Arc<Client>` is otherwise never exposed on the error path.)
    fn kill_on_handshake_failure(client: Arc<Client>, error: McpError) -> McpError {
        client.kill();
        error
    }

    /// Server name this client was configured with.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// The server's `initialize` snapshot, or `None` before the handshake
    /// completed (never once public construction is finished).
    pub fn capabilities(&self) -> Option<ConnectionCapabilities> {
        self.capabilities.get().cloned()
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

    fn request_timeout(&self) -> Duration {
        let override_ms = self.timeout_override_ms.load(Ordering::Relaxed);
        if override_ms > 0 {
            Duration::from_millis(override_ms)
        } else {
            Duration::from_millis(crate::REQUEST_TIMEOUT_MS)
        }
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
    /// transport. See the type docs for the timeout contract.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::Closed);
        }
        match &self.http {
            Some(conn) => self.request_http(conn, method, params).await,
            None => self.request_stdio(method, params).await,
        }
    }

    /// stdio request path: register a pending channel, write the line,
    /// await the reply through the multiplexer.
    async fn request_stdio(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let deadline = Instant::now() + self.request_timeout();

        // Register before writing: an instant reply must never race the
        // insert and be dropped by the reader.
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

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
                self.abandon(id).await;
                self.kill();
                return Err(McpError::Timeout);
            }
        };
        if let Err(e) = wrote {
            self.abandon(id).await;
            // A write failure means the pipe is broken; tear the connection
            // down so later requests fail fast instead of hanging.
            self.kill();
            return Err(McpError::Protocol(format!("write failed: {e}")));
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
                self.abandon(id).await;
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
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        // The whole send+decode is bounded by the same per-request deadline
        // as stdio; expiry is an ambiguous outcome → flag closed.
        let work = self.exchange_http(conn, id, message);
        match tokio::time::timeout(self.request_timeout(), work).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e @ McpError::Http(_))) => {
                // A transport-level failure: the socket/session state is
                // untrustworthy; fail fast on later requests, as stdio does.
                self.abandon(id).await;
                self.mark_closed();
                Err(e)
            }
            Ok(Err(e)) => {
                self.abandon(id).await;
                Err(e)
            }
            Err(_elapsed) => {
                self.abandon(id).await;
                self.mark_closed();
                Err(McpError::Timeout)
            }
        }
    }

    /// Performs the POST and decodes the reply body for `id`.
    ///
    /// Transport-level failures (connect, send, body read) map to
    /// [`McpError::Http`]; protocol-level findings (bad status, bad
    /// envelope, server error) map to [`McpError::Protocol`] /
    /// [`McpError::Json`] and do not tear down the connection.
    async fn exchange_http(
        &self,
        conn: &HttpConn,
        id: u64,
        message: Value,
    ) -> Result<Value, McpError> {
        let request = self.build_http_post(conn, &message);
        let mut response = request
            .send()
            .await
            .map_err(|e| McpError::Http(format!("http request failed: {e}")))?;
        if let Some(session) = response
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
        {
            // Session rotation is legal on long-lived connections: the
            // captured value applies to every later request.
            *conn.session_id.lock().expect("session lock poisoned") = Some(session);
        }
        let status = response.status();
        let content_type = response
            .headers()
            .get("Content-Type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if status == reqwest::StatusCode::ACCEPTED || content_type.is_empty() {
            // Notification-only turn: no response body is available.
            return Ok(Value::Null);
        }
        if !status.is_success() {
            return Err(McpError::Protocol(format!(
                "http status {status} from MCP endpoint"
            )));
        }

        if content_type.starts_with("text/event-stream") {
            return self.read_sse_response(id, &mut response).await;
        }

        let bytes = read_bounded_body(&mut response, MAX_LINE_BYTES).await?;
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
        match &self.http {
            Some(conn) => {
                let request = self.build_http_post(conn, &message);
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

    /// Assembles a POST with the transport's static headers and the
    /// captured session id.
    fn build_http_post(&self, conn: &HttpConn, body: &Value) -> reqwest::RequestBuilder {
        let mut request = conn
            .http
            .post(&conn.url)
            .header("Accept", "application/json, text/event-stream");
        for (key, value) in &conn.headers {
            request = request.header(key.as_str(), value.as_str());
        }
        let request = match conn
            .session_id
            .lock()
            .expect("session lock poisoned")
            .clone()
        {
            Some(session) => request.header("Mcp-Session-Id", session),
            None => request,
        };
        request.json(body)
    }

    /// Removes a pending id, dropping its (unused) reply channel.
    ///
    /// A late response to the abandoned id is then dropped by the reader
    /// with a trace, keeping cancellation safe at the protocol level.
    async fn abandon(&self, id: u64) {
        self.pending.lock().await.remove(&id);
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

    /// Marks an HTTP connection unusable (timeout / transport error).
    /// There is no child to kill; liveness reporting flips off immediately.
    fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Invokes one tool on the server, returning the `result` object.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    /// Shuts the connection down (best effort).
    ///
    /// stdio: kill the child first, then await the reader so its stdout EOF
    /// path drains and retires any still-pending replies; never hold a lock
    /// across an await point. HTTP: everything is already request-scoped;
    /// only the closed flag flips.
    pub async fn shutdown(self: Arc<Self>) {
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
        return Some(Err(McpError::Protocol(format!("server error: {error}"))));
    }
    Some(Ok(value.get("result").cloned().unwrap_or(Value::Null)))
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
            Err(McpError::Protocol(format!("server error: {error}")))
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
async fn demux(line: &[u8], pending: &PendingMap) {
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
        tracing::trace!(target: "agentos_mcp", "dropping server notification without id");
        return;
    };
    let sender = pending.lock().await.remove(&id);
    match sender {
        Some(sender) => {
            let reply = if let Some(error) = value.get("error") {
                Err(McpError::Protocol(format!("server error: {error}")))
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
async fn reader_task(
    stdout: ChildStdout,
    pending: PendingMap,
    child: Arc<StdMutex<Option<Child>>>,
    closed: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let failure;
    loop {
        match read_limited_line(&mut reader, &mut line).await {
            Ok(0) => {
                failure = None;
                break;
            }
            Ok(_) => demux(&line, &pending).await,
            Err(e) => {
                // Cap exceeded or read failed — the stream is untrusted or
                // broken; the connection cannot continue meaningfully.
                kill_child(&child, &closed);
                failure = Some(e);
                break;
            }
        }
    }
    closed.store(true, Ordering::SeqCst);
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
