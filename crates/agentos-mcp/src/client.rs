//! JSON-RPC 2.0 over stdio with a sequential request/response loop.
//!
//! Calls are serialized per server connection: request ids round-trip
//! strictly, responses resolve futures one at a time. Concurrent MCP tool
//! calls from the executor are multiplexed onto this single connection.
//! Requests carry the [`crate::REQUEST_TIMEOUT_MS`] deadline.

use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio::time::Duration;

use serde_json::{Value, json};

use crate::McpError;

pub struct Client {
    child: Mutex<Option<Child>>,
    stdin: Mutex<tokio::process::ChildStdin>,
    stdout: Mutex<BufReader<tokio::process::ChildStdout>>,
    next_id: Mutex<u64>,
    server_name: String,
}

pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables handed to the server process.
    pub env: std::collections::HashMap<String, String>,
}

/// Measures per-RPC deadline.
pub(crate) fn request_timeout() -> Duration {
    Duration::from_millis(crate::REQUEST_TIMEOUT_MS)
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
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(stdin),
            stdout: Mutex::new(BufReader::new(stdout)),
            next_id: Mutex::new(1),
            server_name: config.name.clone(),
        });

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
    /// Only responses to *this* id are accepted; unrelated lines are
    /// dropped (notifications). Late responses from abandoned ids are likewise
    /// discarded — constructs make cancellation safe at the protocol level.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = {
            let mut next = self.next_id.lock().await;
            let id = *next;
            *next += 1;
            id
        };
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        {
            let mut stdin = self.stdin.lock().await;
            stdin
                .write_all(format!("{}\n", message).as_bytes())
                .await
                .map_err(|e| McpError::Protocol(format!("write failed: {e}")))?;
            stdin.flush().await.map_err(McpError::from)?;
        }

        let deadline = tokio::time::sleep(request_timeout());
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => return Err(McpError::Timeout),
                line = self.read_line() => {
                    let line = line?;
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let value: Value = serde_json::from_str(trimmed)
                        .map_err(McpError::from)?;
                    // Only 2.0 responses with matching id proceed.
                    if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
                        continue;
                    }
                    if value.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    if let Some(error) = value.get("error") {
                        return Err(McpError::Protocol(format!(
                            "server error: {error}"
                        )));
                    }
                    return Ok(value.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        }
    }

    /// Reads one raw line from the server's stdout.
    async fn read_line(&self) -> Result<String, McpError> {
        let mut stdout = self.stdout.lock().await;
        let mut line = String::new();
        match tokio::time::timeout(request_timeout(), stdout.read_line(&mut line)).await {
            Ok(Ok(0)) => Err(McpError::Closed),
            Ok(Ok(_)) => Ok(line),
            Ok(Err(e)) => Err(McpError::Protocol(format!("read failed: {e}"))),
            Err(_) => Err(McpError::Timeout),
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
    pub async fn shutdown(self: Arc<Self>) {
        let mut guard = self.child.lock().await;
        if let Some(mut child) = guard.take() {
            let _ = child.start_kill();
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
