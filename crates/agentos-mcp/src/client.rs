//! JSON-RPC 2.0 over stdio with id-multiplexed responses.
//!
//! Each request registers a one-shot channel keyed by its id *before* the
//! request is written to the server; a single dedicated reader task owns
//! the child's stdout and demultiplexes responses to the waiting requests.
//! Concurrent MCP tool calls from the executor are therefore safe on one
//! connection: a response always resolves the request that owns its id,
//! regardless of arrival order (out-of-order replies included). Server
//! notifications and responses for abandoned ids (timed-out or cancelled
//! callers) are traced and dropped.
//!
//! Requests carry the [`crate::REQUEST_TIMEOUT_MS`] deadline, overridable
//! per client via [`Client::with_request_timeout`]. A deadline expiry is an
//! explicit ambiguous-outcome signal — the server may or may not have acted
//! on the request — so the child process is killed and the pending channel
//! cleared. This is **not** an at-least-once (or at-most-once) contract;
//! callers needing stronger delivery semantics must deduplicate upstream.

use std::collections::HashMap;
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

pub struct Client {
    child: Arc<StdMutex<Option<Child>>>,
    stdin: Mutex<ChildStdin>,
    pending: PendingMap,
    reader: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    timeout_override_ms: AtomicU64,
    server_name: String,
}

pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables handed to the server process.
    pub env: std::collections::HashMap<String, String>,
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
            stdin: Mutex::new(stdin),
            pending: Arc::new(Mutex::new(Pending::new())),
            reader: StdMutex::new(None),
            next_id: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
            timeout_override_ms: AtomicU64::new(0),
            server_name: config.name.clone(),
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
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "agentos", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .await?;
        client
            .notify("notifications/initialized", json!({}))
            .await?;

        let tools = client.list_tools().await?;
        Ok((client, tools))
    }

    /// Server name this client was configured with.
    pub fn server_name(&self) -> &str {
        &self.server_name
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

    /// `tools/list` returning raw tool descriptors.
    async fn list_tools(&self) -> Result<Vec<Value>, McpError> {
        let response = self.request("tools/list", json!({})).await?;
        let tools = response
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools)
    }

    /// Sends a notification (no id, no response expected).
    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(format!("{}\n", message).as_bytes())
            .await
            .map_err(|e| McpError::Protocol(format!("write failed: {e}")))?;
        stdin.flush().await.map_err(McpError::from)
    }

    /// Sends a request and awaits the matching response id.
    ///
    /// The reply is routed back through the multiplexer's pending map by the
    /// dedicated reader task, so concurrent and out-of-order responses are
    /// resolved correctly. When the deadline expires the connection is killed
    /// (see the type docs on the ambiguous-outcome contract) and any late
    /// reply is dropped by the reader as an abandoned id.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpError::Closed);
        }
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
            stdin.write_all(format!("{}\n", message).as_bytes()).await?;
            stdin.flush().await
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
        if let Some(mut child) = self.child.lock().expect("child lock poisoned").take() {
            let _ = child.start_kill();
        }
    }

    /// Invokes one tool on the server, returning the `result` object.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    /// Shuts down the server process (best effort).
    ///
    /// Order matters: kill the child first, then await the reader so its
    /// stdout EOF path drains and retires any still-pending replies. The
    /// locks are never held across an await point.
    pub async fn shutdown(self: Arc<Self>) {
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

/// Kills the child and flags the connection closed (no double-kill possible).
fn kill_child(child: &Arc<StdMutex<Option<Child>>>, closed: &AtomicBool) {
    closed.store(true, Ordering::SeqCst);
    if let Some(mut child) = child.lock().expect("child lock poisoned").take() {
        let _ = child.start_kill();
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

impl Drop for Client {
    fn drop(&mut self) {
        // No awaits on the drop path (`start_kill` is sync). Kill first:
        // the reader then exits on the child's stdout EOF, and is aborted
        // below in case it was still parked inside a read. `take()` makes
        // double-kill (Drop racing a timeout/shutdown kill) impossible.
        self.kill();
        if let Some(handle) = self.reader.lock().expect("reader lock poisoned").take() {
            handle.abort();
        }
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
