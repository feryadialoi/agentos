//! Integration tests for the MCP Streamable HTTP transport against a
//! hand-rolled HTTP/1.1 loopback server (no new dependencies).
//!
//! The puppet server speaks MCP 2025-03-26 style Streamable HTTP: POSTs
//! of single JSON-RPC messages, `Mcp-Session-Id` issuance/verification,
//! `application/json` and hand-assembled `text/event-stream` replies.
//! Two flavors exist: capable (tools + resources + prompts) and bare
//! (tools only) — the latter exercises the capability-skip path.

use std::sync::Arc;
use std::time::Duration;

use agentos_mcp::McpError;
use agentos_mcp::client::{Client, HttpConfig, HttpOptions};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const SESSION_ID: &str = "sess-42";

/// Every notification any puppet received, keyed by the puppet's port so
/// tests running in parallel only see their own.
static NOTIFICATIONS: std::sync::Mutex<Vec<(u16, Value)>> = std::sync::Mutex::new(Vec::new());

/// Waits up to two seconds for the puppet on `addr` to receive a
/// `notifications/cancelled`, returning its params.
async fn cancelled_notice(addr: std::net::SocketAddr) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let found = NOTIFICATIONS
            .lock()
            .expect("notifications lock")
            .iter()
            .find(|(port, body)| {
                *port == addr.port() && body["method"] == "notifications/cancelled"
            })
            .map(|(_, body)| body["params"].clone());
        if let Some(params) = found {
            return params;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no notifications/cancelled reached the server"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// One accepted request, decoded for routing.
struct HttpRequest {
    body: Value,
    session_header: Option<String>,
}

/// Spawns the loopback MCP puppet serving `capability_keys`.
async fn spawn_puppet(capability_keys: &[&str]) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral");
    let addr = listener.local_addr().expect("listener addr");
    let capabilities = json!(
        capability_keys
            .iter()
            .map(|key| (key.to_string(), json!({})))
            .collect::<serde_json::Map<String, Value>>()
    );
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let capabilities = capabilities.clone();
            tokio::spawn(handle_conn(stream, capabilities));
        }
    });
    addr
}

fn connect_config(addr: std::net::SocketAddr, name: &str) -> HttpConfig {
    HttpConfig {
        name: name.to_owned(),
        url: format!("http://{addr}/mcp"),
        headers: Default::default(),
    }
}

async fn connect_full(addr: std::net::SocketAddr, name: &str) -> Arc<Client> {
    let (client, tools) = Client::connect_http(&connect_config(addr, name), HttpOptions::default())
        .await
        .expect("connect_http + tools/list");
    assert_eq!(tools.len(), 2, "echo and hang are announced");
    client
}

/// Reads exactly one request from the connection (headers + content-length
/// body), tolerating buffered arrival.
async fn read_request(stream: &mut TcpStream) -> HttpRequest {
    let mut buf: Vec<u8> = Vec::new();
    let (header_end, content_length) = loop {
        let mut chunk = [0u8; 4096];
        let read = stream
            .read(&mut chunk)
            .await
            .expect("reading request bytes");
        assert!(read > 0, "connection closed mid-request");
        buf.extend_from_slice(&chunk[..read]);
        if let Some(end) = find_header_end(&buf) {
            let headers = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (end + 4, content_length);
        }
    };
    let mut total = buf.len();
    while total < header_end + content_length {
        let mut chunk = [0u8; 4096];
        let read = stream
            .read(&mut chunk)
            .await
            .expect("reading request body bytes");
        assert!(read > 0, "connection closed mid-body");
        buf.extend_from_slice(&chunk[..read]);
        total += read;
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_length]).into_owned();
    let session_header = parse_headers(&buf[..header_end])
        .into_iter()
        .find_map(|(k, v)| (k == "mcp-session-id").then_some(v));
    let body: Value = serde_json::from_str(&body).expect("puppet decodes request body");
    HttpRequest {
        body,
        session_header,
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_headers(headers: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(headers)
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect()
}

async fn handle_conn(mut stream: TcpStream, capabilities: Value) {
    let request = read_request(&mut stream).await;
    let method = request
        .body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let id = request.body.get("id").and_then(Value::as_u64);

    if method == "initialize" {
        let result = json!({
            "protocolVersion": "2025-03-26",
            "capabilities": capabilities,
            "serverInfo": { "name": "fake-http", "version": "0.1.0" },
        });
        respond_json(
            &mut stream,
            ResultEnvelope::ok(id.expect("initialize id"), result),
            true,
        )
        .await;
        return;
    }

    if method.starts_with("notifications/") {
        if let Ok(local) = stream.local_addr() {
            NOTIFICATIONS
                .lock()
                .expect("notifications lock")
                .push((local.port(), request.body.clone()));
        }
        // 202 Accepted, empty body: notification-only turn.
        let _ = stream
            .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
            .await;
        let _ = stream.shutdown().await;
        return;
    }

    // Every round-trip request after initialize must echo the session id.
    if request.session_header.as_deref() != Some(SESSION_ID) {
        let error = json!({"code": -32001, "message": "missing or wrong Mcp-Session-Id"});
        respond_json(
            &mut stream,
            ResultEnvelope::err(id.unwrap_or(0), error),
            true,
        )
        .await;
        return;
    }

    match method.as_str() {
        "tools/list" => {
            let result = json!({
                "tools": [
                    {
                        "name": "echo",
                        "description": "Echoes its text argument.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"text": {"type": "string"}},
                            "required": ["text"],
                        },
                    },
                    {
                        "name": "hang",
                        "description": "Never responds (timeout tests).",
                        "inputSchema": {"type": "object"},
                    },
                ],
            });
            respond_json(
                &mut stream,
                ResultEnvelope::ok(id.expect("tools/list id"), result),
                true,
            )
            .await;
        }
        "tools/call" => {
            let name = tool_name(&request.body);
            match name.as_str() {
                "echo" => {
                    let text = tool_text(&request.body);
                    let result = json!({
                        "content": [{"type": "text", "text": format!("echo: {text}")}],
                        "isError": false,
                    });
                    respond_json(
                        &mut stream,
                        ResultEnvelope::ok(id.expect("call id"), result),
                        true,
                    )
                    .await;
                }
                "hang" => {
                    // Never responds: the caller's deadline decides.
                    std::future::pending::<()>().await;
                }
                "invalid_json" => {
                    // Application/json but not JSON: the client must
                    // propagate the parse failure.
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                              Connection: close\r\n\r\nnot-json-at-all",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                }
                "sse" => {
                    let arg = tool_text(&request.body);
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id.expect("call id"),
                        "result": {
                            "content": [{"type": "text", "text": format!("haiku: {arg}")}],
                            "isError": false,
                        },
                    });
                    let payload = format!("event: message\r\ndata: {reply}\r\n\r\n");
                    let head = concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Type: text/event-stream\r\n",
                        "Connection: close\r\n\r\n",
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(payload.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
                _ => {
                    let error = json!({"code": -32602, "message": "unknown tool"});
                    respond_json(
                        &mut stream,
                        ResultEnvelope::err(id.unwrap_or(0), error),
                        true,
                    )
                    .await;
                }
            }
        }
        "resources/list" => {
            let result = json!({
                "resources": [
                    {"uri": "file:///demo/a.txt", "name": "demo-a", "mimeType": "text/plain"},
                ],
            });
            respond_json(
                &mut stream,
                ResultEnvelope::ok(id.expect("resources/list id"), result),
                true,
            )
            .await;
        }
        "resources/read" => {
            let result = json!({
                "contents": [
                    {"uri": "file:///demo/a.txt", "mimeType": "text/plain", "text": "demo contents"},
                ],
            });
            respond_json(
                &mut stream,
                ResultEnvelope::ok(id.expect("resources/read id"), result),
                true,
            )
            .await;
        }
        "prompts/list" => {
            let result = json!({
                "prompts": [
                    {"name": "greet", "arguments": [{"name": "who", "required": true}]},
                ],
            });
            respond_json(
                &mut stream,
                ResultEnvelope::ok(id.expect("prompts/list id"), result),
                true,
            )
            .await;
        }
        "prompts/get" => {
            let who = request
                .body
                .pointer("/params/arguments/who")
                .and_then(Value::as_str)
                .unwrap_or("stranger");
            let result = json!({
                "messages": [
                    {"role": "user", "content": {"type": "text", "text": format!("hello {who}")}},
                ],
            });
            respond_json(
                &mut stream,
                ResultEnvelope::ok(id.expect("prompts/get id"), result),
                true,
            )
            .await;
        }
        _ => {
            let error = json!({"code": -32601, "message": "method not found"});
            respond_json(
                &mut stream,
                ResultEnvelope::err(id.unwrap_or(0), error),
                true,
            )
            .await;
        }
    }
}

struct ResultEnvelope {
    value: Value,
}

impl ResultEnvelope {
    fn ok(id: u64, result: Value) -> Self {
        Self {
            value: json!({"jsonrpc": "2.0", "id": id, "result": result}),
        }
    }
    fn err(id: u64, error: Value) -> Self {
        Self {
            value: json!({"jsonrpc": "2.0", "id": id, "error": error}),
        }
    }
}

async fn respond_json(stream: &mut TcpStream, envelope: ResultEnvelope, session: bool) {
    let body = envelope.value.to_string();
    let mut head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if session {
        head.push_str(&format!("Mcp-Session-Id: {SESSION_ID}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn tool_name(request: &Value) -> String {
    request
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn tool_text(request: &Value) -> String {
    request
        .pointer("/params/arguments/text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn handshake_captures_capabilities_and_session() {
    let addr = spawn_puppet(&["tools", "resources", "prompts"]).await;
    let client = connect_full(addr, "boot").await;
    let caps = client.capabilities().expect("capabilities captured");
    assert_eq!(caps.protocol_version, "2025-03-26");
    assert_eq!(caps.server_name, "fake-http");
    assert_eq!(caps.server_version, "0.1.0");
    assert_eq!(caps.transport, agentos_mcp::client::TransportKind::Http);
    assert_eq!(caps.session_id.as_deref(), Some(SESSION_ID));
    assert!(caps.has("tools") && caps.has("resources") && caps.has("prompts"));
    assert!(client.is_connected());
    let closing = client.clone();
    closing.shutdown().await;
    assert!(!client.is_connected());
}

#[tokio::test]
async fn tools_call_echoes_with_session_header_verification() {
    let addr = spawn_puppet(&["tools", "resources", "prompts"]).await;
    let client = connect_full(addr, "echo").await;
    let result = client
        .call_tool("echo", json!({"text": "hello http"}))
        .await
        .expect("call succeeds");
    assert_eq!(
        result.pointer("/content/0/text").and_then(Value::as_str),
        Some("echo: hello http")
    );
    // Missing args → server-side error propagates through the envelope.
    let err = client
        .call_tool("nope", json!({}))
        .await
        .expect_err("unknown tool");
    assert!(
        matches!(err, McpError::Protocol(ref m) if m.contains("unknown tool")),
        "{err:?}"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn sse_response_resolves_from_event_stream() {
    let addr = spawn_puppet(&["tools", "resources", "prompts"]).await;
    let client = connect_full(addr, "sse").await;
    let result = client
        .call_tool("sse", json!({"text": "over the wire"}))
        .await
        .expect("sse calls resolve");
    assert_eq!(
        result.pointer("/content/0/text").and_then(Value::as_str),
        Some("haiku: over the wire")
    );
    client.shutdown().await;
}

#[tokio::test]
async fn concurrent_tool_calls_multistream_over_one_client() {
    let addr = spawn_puppet(&["tools", "resources", "prompts"]).await;
    let client = connect_full(addr, "conc").await;
    let (a, b) = tokio::join!(
        client.call_tool("echo", json!({"text": "one"})),
        client.call_tool("echo", json!({"text": "two"})),
    );
    let a = a.expect("first call");
    let b = b.expect("second call");
    assert_eq!(
        a.pointer("/content/0/text").and_then(Value::as_str),
        Some("echo: one")
    );
    assert_eq!(
        b.pointer("/content/0/text").and_then(Value::as_str),
        Some("echo: two")
    );
    client.shutdown().await;
}

/// One refused connection used to mark the server as down, and every call
/// beside it failed without being sent.
#[tokio::test]
async fn calls_get_through_when_connections_are_refused_for_a_moment() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("listener addr");
    let serve = |listener: TcpListener| {
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(handle_conn(stream, json!({ "tools": {} })));
            }
        })
    };
    let before = serve(listener);
    let client = connect_full(addr, "refusing").await;
    before.abort();
    let _ = before.await;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _serving = serve(TcpListener::bind(addr).await.expect("bind again"));
    });
    let calls = (0..6).map(|n| client.call_tool("echo", json!({ "n": n })));
    for outcome in futures::future::join_all(calls).await {
        outcome.expect("sent in the end");
    }
}

#[tokio::test]
async fn resources_and_prompts_roundtrip() {
    let addr = spawn_puppet(&["tools", "resources", "prompts"]).await;
    let client = connect_full(addr, "res").await;

    let resources = client.list_resources().await.expect("list resources");
    assert_eq!(resources.len(), 1);
    assert_eq!(
        resources[0].get("uri").and_then(Value::as_str),
        Some("file:///demo/a.txt")
    );
    let read = client
        .read_resource("file:///demo/a.txt")
        .await
        .expect("read resource");
    assert_eq!(
        read.pointer("/contents/0/text").and_then(Value::as_str),
        Some("demo contents")
    );

    let prompts = client.list_prompts().await.expect("list prompts");
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        prompts[0].get("name").and_then(Value::as_str),
        Some("greet")
    );
    let prompt = client
        .get_prompt("greet", json!({"who": "mcp"}))
        .await
        .expect("get prompt");
    assert_eq!(
        prompt
            .pointer("/messages/0/content/text")
            .and_then(Value::as_str),
        Some("hello mcp")
    );
    client.shutdown().await;
}

/// A server without `resources`/`prompts` capabilities skips politely with
/// the typed error instead of issuing doomed requests.
#[tokio::test]
async fn missing_capabilities_fail_with_typed_error() {
    let addr = spawn_puppet(&["tools"]).await;
    let (client, _) = Client::connect_http(&connect_config(addr, "bare"), HttpOptions::default())
        .await
        .expect("connect");
    let err = client.list_resources().await.expect_err("no resources cap");
    assert!(
        matches!(err, McpError::CapabilityMissing(ref f) if f == "resources"),
        "{err:?}"
    );
    let err = client
        .get_prompt("greet", json!({}))
        .await
        .expect_err("no prompts cap");
    assert!(
        matches!(err, McpError::CapabilityMissing(ref f) if f == "prompts"),
        "{err:?}"
    );
    client.shutdown().await;
}

/// A hanging tool call exceeds the per-request deadline; the timeout is
/// the ambiguous-outcome signal for that call alone, so the next request
/// completes on the same session.
#[tokio::test]
async fn timeout_fails_one_call_and_the_next_call_still_works() {
    let addr = spawn_puppet(&["tools", "resources", "prompts"]).await;
    let (client, _) = Client::connect_http(
        &connect_config(addr, "hang"),
        HttpOptions {
            oauth: None,
            name: None,
            headers: Default::default(),
            request_timeout: Some(Duration::from_millis(400)),
        },
    )
    .await
    .expect("connect");
    let started = std::time::Instant::now();
    let err = client
        .call_tool("hang", json!({"text": "x"}))
        .await
        .expect_err("hang must time out");
    assert!(matches!(err, McpError::Timeout), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(2));

    let started = std::time::Instant::now();
    let out = client
        .call_tool("echo", json!({"text": "again"}))
        .await
        .expect("the next call uses the same http session");
    assert_eq!(
        out.pointer("/content/0/text").and_then(Value::as_str),
        Some("echo: again")
    );
    assert!(started.elapsed() < Duration::from_secs(10), "no hang");
    // The timed-out call (initialize 1, tools/list 2, hang 3) is cancelled
    // on the server too.
    assert_eq!(cancelled_notice(addr).await["requestId"], 3);
    client.shutdown().await;
}

/// A call whose future is dropped before the reply sends the MCP
/// `notifications/cancelled` with its request id.
#[tokio::test]
async fn dropped_call_sends_cancelled_notification() {
    let addr = spawn_puppet(&["tools", "resources", "prompts"]).await;
    let client = connect_full(addr, "drop").await;
    let dropped = tokio::time::timeout(
        Duration::from_millis(200),
        client.call_tool("hang", json!({})),
    )
    .await;
    assert!(dropped.is_err(), "hang must still be pending");
    let notice = cancelled_notice(addr).await;
    assert_eq!(notice["requestId"], 3, "{notice}");
    assert!(notice["reason"].is_string(), "{notice}");
    client.shutdown().await;
}

/// A `application/json` body that is not JSON at all propagates the parse
/// failure as the typed json-mapping error.
#[tokio::test]
async fn invalid_json_body_propagates_parse_error() {
    let addr = spawn_puppet(&["tools", "resources", "prompts"]).await;
    let client = connect_full(addr, "bad").await;
    let err = client
        .call_tool("invalid_json", json!({}))
        .await
        .expect_err("garbage body must fail as json mapping");
    assert!(matches!(err, McpError::Json(_)), "{err:?}");
    client.shutdown().await;
}
