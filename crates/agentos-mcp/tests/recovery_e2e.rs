//! Recovery end to end: MCP tool calls from a long-running agent keep working
//! across connection drops, expired sessions, slow calls, token expiry, and a
//! server that was down at startup. Offline: the stdio cases use this crate's
//! fake server, the HTTP cases a hand-rolled loopback puppet.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos::mcp_registration::register_configured;
use agentos_codemode::AllowAllGate;
use agentos_core::{Tool, ToolContext};
use agentos_mcp::client::{Client, HttpConfig, HttpOptions, McpServerConfig};
use agentos_mcp::oauth::{OAuthRuntime, params_for};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const FAKE_SERVER: &str = env!("CARGO_BIN_EXE_fake-mcp-server");

fn tool_context(workspace: &Path) -> ToolContext {
    ToolContext {
        workspace: workspace.to_path_buf(),
        cancellation: CancellationToken::new(),
        approval: None,
        caller: None,
        owner: false,
    }
}

/// The servers of the person who runs the tests are not part of them.
fn without_user_config() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe { std::env::set_var("AGENTOS_USER_CONFIG", "") });
}

/// A workspace configuring one stdio server `fake` with the given env.
fn stdio_workspace(env: &[(&str, &str)]) -> tempfile::TempDir {
    without_user_config();
    let dir = tempfile::tempdir().expect("tmp");
    std::fs::create_dir_all(dir.path().join(".agentos")).unwrap();
    let env: serde_json::Map<String, Value> = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), json!(value)))
        .collect();
    let config = json!({
        "mcp": { "servers": { "fake": {
            "transport": "stdio",
            "command": FAKE_SERVER,
            "env": env,
        } } }
    });
    std::fs::write(
        dir.path().join(".agentos").join("agentos.jsonc"),
        config.to_string(),
    )
    .unwrap();
    dir
}

/// The model-facing Code Mode tools of an agent assembled the way serve
/// mode assembles it.
struct CodeMode {
    agent: agentos::Agent,
    context: ToolContext,
}

impl CodeMode {
    async fn assemble(workspace: &Path) -> (Self, agentos::mcp_registration::LoadedMcp) {
        let (builder, loaded) = register_configured(
            agentos::Agent::builder(),
            workspace,
            Arc::new(AllowAllGate),
            None,
        )
        .await
        .expect("registration works");
        let agent = builder
            .workspace(workspace)
            .with_mock_provider(Vec::new())
            .model("mock/mock")
            .build()
            .expect("agent builds");
        (
            Self {
                agent,
                context: tool_context(workspace),
            },
            loaded,
        )
    }

    async fn execute(&self, code: &str) -> Value {
        let tool = self.agent.registry_tool("mcp_execute").expect("runner");
        let out = tool
            .execute(&json!({ "code": code }), &self.context)
            .await
            .expect("script runs");
        serde_json::from_str(&out.content).expect("envelope parses")
    }

    async fn discover(&self, input: Value) -> Value {
        let tool = self.agent.registry_tool("mcp_discover").expect("discover");
        let out = tool
            .execute(&input, &self.context)
            .await
            .expect("discover runs");
        serde_json::from_str(&out.content).expect("discover parses")
    }
}

/// The acceptance scenario: the server dies mid-call, the model gets an
/// honest catchable error, and the next call in the same script succeeds
/// on a restarted server with no operator involved.
#[tokio::test(flavor = "multi_thread")]
async fn connection_drop_recovers_automatically_through_code_mode() {
    let dir = stdio_workspace(&[("FAKE_MCP_LIST_ALL", "1")]);
    let (code_mode, loaded) = CodeMode::assemble(dir.path()).await;
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

    let result = code_mode
        .execute(
            r#"
let caught;
try { await mcp.call("fake.die", {}); } catch (e) {
    caught = {code: e.code, server: e.server, tool: e.tool, message: e.message};
}
const after = await mcp.call("fake.echo", {text: "back"});
return {caught, after};
"#,
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    let caught = &result["data"]["caught"];
    assert_eq!(caught["code"], "disconnected", "{result}");
    assert_eq!(caught["server"], "fake");
    assert_eq!(caught["tool"], "fake.die");
    assert!(
        caught["message"].as_str().unwrap().contains("may already"),
        "the model is told the outcome is unknown: {caught}"
    );
    assert_eq!(result["data"]["after"], "echo: back");

    // A server that dies while idle recovers without any failed call.
    let _ = code_mode
        .execute(r#"try { await mcp.call("fake.die", {}); } catch (e) {} return 1;"#)
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let result = code_mode
        .execute(r#"return await mcp.call("fake.echo", {text: "idle"});"#)
        .await;
    assert_eq!(result["data"], "echo: idle", "{result}");
}

/// A tool-level error stays distinguishable from a transport failure, and
/// the connection stays up after it.
#[tokio::test(flavor = "multi_thread")]
async fn tool_errors_are_distinct_from_transport_failures() {
    let dir = stdio_workspace(&[]);
    let (code_mode, _loaded) = CodeMode::assemble(dir.path()).await;
    let result = code_mode
        .execute(
            r#"
let code;
try { await mcp.call("fake.echo", {text: "boom"}); } catch (e) { code = e.code; }
return {code, next: await mcp.call("fake.echo", {text: "fine"})};
"#,
        )
        .await;
    assert_eq!(result["data"]["code"], "tool_error", "{result}");
    assert_eq!(result["data"]["next"], "echo: fine");
}

/// Non-text blocks reach the script as labelled text: nothing crashes and
/// nothing silently vanishes.
#[tokio::test(flavor = "multi_thread")]
async fn non_text_results_are_labelled_not_dropped() {
    let dir = stdio_workspace(&[("FAKE_MCP_LIST_ALL", "1")]);
    let (code_mode, _loaded) = CodeMode::assemble(dir.path()).await;
    let result = code_mode
        .execute(r#"return await mcp.call("fake.rich", {});"#)
        .await;
    let text = result["data"].as_str().expect("text result");
    for expected in [
        "caption",
        "[image content omitted: image/png, about 6 bytes",
        "[audio content omitted: audio/wav",
        "[resource file:///a.txt]\ninline body",
        "[resource content omitted: application/zip, about 6 bytes",
        "from file:///b.bin",
        "[resource link: file:///c.txt (c)]",
        "[unsupported content type: mystery]",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in {text}");
    }
    assert!(!text.contains("QUJDRA=="), "base64 stays out: {text}");
}

/// A server down at boot does not stay gone: discovery reports why, a call
/// fails with the real cause rather than "unknown tool", and the tools
/// appear in the running agent once it is up. Toggling acts at once.
#[tokio::test(flavor = "multi_thread")]
async fn catalog_follows_the_server_without_a_restart() {
    let marker_dir = tempfile::tempdir().expect("tmp");
    let marker = marker_dir.path().join("up");
    let marker_text = marker.to_str().unwrap().to_owned();
    let dir = stdio_workspace(&[("FAKE_MCP_REQUIRE_FILE", &marker_text)]);
    let (code_mode, loaded) = CodeMode::assemble(dir.path()).await;
    assert_eq!(loaded.unavailable, vec!["fake".to_owned()]);
    assert!(
        loaded.warnings.iter().any(|w| w.contains("connect failed")),
        "{:?}",
        loaded.warnings
    );

    let found = code_mode.discover(json!({})).await;
    assert_eq!(found["count"], 0, "{found}");
    assert_eq!(found["unavailable"][0]["server"], "fake", "{found}");
    assert_eq!(found["unavailable"][0]["status"], "disconnected", "{found}");

    let call = r#"try { return await mcp.call("fake.echo", {text: "x"}); }
                  catch (e) { return {code: e.code, server: e.server}; }"#;
    let result = code_mode.execute(call).await;
    assert_eq!(result["data"]["code"], "disconnected", "{result}");
    assert_eq!(result["data"]["server"], "fake", "{result}");

    // The operator fixes the cause; `/mcp reconnect` lands in the live agent.
    std::fs::write(&marker, "up").unwrap();
    let hub = code_mode.agent.mcp_hub().expect("hub attached").clone();
    let entry = agentos::Config::load(dir.path())
        .unwrap()
        .mcp
        .unwrap()
        .servers
        .unwrap()
        .remove("fake")
        .unwrap();
    let outcome = hub.reconnect("fake", &entry).await;
    assert!(
        matches!(
            outcome,
            agentos::mcp_hub::ConnectOutcome::Connected { tools: 1, .. }
        ),
        "{outcome:?}"
    );
    let found = code_mode.discover(json!({})).await;
    assert_eq!(found["count"], 1, "{found}");
    assert!(found.get("unavailable").is_none(), "{found}");
    assert_eq!(code_mode.execute(call).await["data"], "echo: x");

    // Disabling stops calls in the running agent at once...
    hub.set_enabled("fake", false);
    let found = code_mode.discover(json!({})).await;
    assert_eq!(found["count"], 0, "{found}");
    assert_eq!(found["unavailable"][0]["status"], "disabled", "{found}");
    let result = code_mode.execute(call).await;
    assert_eq!(result["data"]["code"], "disabled", "{result}");

    // ...and enabling restores them with no explicit reconnect.
    hub.set_enabled("fake", true);
    assert_eq!(code_mode.execute(call).await["data"], "echo: x");
}

/// With no operator at all, a down server joins the catalog on its own once
/// the retry delay has passed.
#[tokio::test(flavor = "multi_thread")]
async fn a_down_server_is_retried_on_its_own() {
    let marker_dir = tempfile::tempdir().expect("tmp");
    let marker = marker_dir.path().join("up");
    let dir = stdio_workspace(&[("FAKE_MCP_REQUIRE_FILE", marker.to_str().unwrap())]);
    let (code_mode, _loaded) = CodeMode::assemble(dir.path()).await;
    std::fs::write(&marker, "up").unwrap();

    // Inside the retry window nothing is attempted yet.
    let found = code_mode.discover(json!({})).await;
    assert_eq!(found["count"], 0, "{found}");

    tokio::time::sleep(Duration::from_millis(2_100)).await;
    let found = code_mode.discover(json!({})).await;
    assert_eq!(found["count"], 1, "{found}");
}

/// Reviving a dead stdio server backs off between failures and recovers
/// once the cause clears.
#[tokio::test(flavor = "multi_thread")]
async fn stdio_revive_failures_back_off_then_recover() {
    let marker_dir = tempfile::tempdir().expect("tmp");
    let marker = marker_dir.path().join("up");
    std::fs::write(&marker, "up").unwrap();
    let config = McpServerConfig {
        name: "fake".into(),
        command: FAKE_SERVER.into(),
        args: vec![],
        folder: None,
        env: [
            (
                "FAKE_MCP_REQUIRE_FILE".to_owned(),
                marker.to_str().unwrap().to_owned(),
            ),
            ("FAKE_MCP_LIST_ALL".to_owned(), "1".to_owned()),
        ]
        .into_iter()
        .collect(),
    };
    let (client, _) = Client::connect(&config).await.expect("connects");
    let epoch = client.connection_epoch();
    let _ = client.call_tool("die", json!({})).await;
    std::fs::remove_file(&marker).unwrap();

    let first = client
        .call_tool("echo", json!({"text": "x"}))
        .await
        .expect_err("the server cannot start");
    assert_ne!(first.kind(), "needs_auth", "{first:?}");
    let paused = client
        .call_tool("echo", json!({"text": "x"}))
        .await
        .expect_err("inside the backoff window");
    assert_eq!(paused.kind(), "not_delivered", "{paused:?}");
    assert!(paused.to_string().contains("reconnect paused"), "{paused}");

    std::fs::write(&marker, "up").unwrap();
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let reply = client
        .call_tool("echo", json!({"text": "again"}))
        .await
        .expect("recovers after the window");
    assert_eq!(
        reply.pointer("/content/0/text").and_then(Value::as_str),
        Some("echo: again")
    );
    assert!(client.connection_epoch() > epoch);
}

/// Replies from a killed process can never answer a request sent to its
/// replacement: ids stay monotonic across restarts, and concurrent calls on
/// the revived connection each get their own reply.
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_calls_after_a_restart_stay_correlated() {
    let config = McpServerConfig {
        name: "fake".into(),
        command: FAKE_SERVER.into(),
        args: vec![],
        env: HashMap::new(),
        folder: None,
    };
    let (client, _) = Client::connect(&config).await.expect("connects");
    let client = client.with_request_timeout(Duration::from_millis(300));
    let timed_out = client.call_tool("hang", json!({})).await;
    assert!(timed_out.is_err(), "the deadline fires");

    let client = client.with_request_timeout(Duration::from_secs(10));
    let (slow, fast) = tokio::join!(
        client.call_tool("echo", json!({"text": "slow", "delay_ms": 200})),
        client.call_tool("echo", json!({"text": "fast"})),
    );
    assert_eq!(
        slow.unwrap().pointer("/content/0/text"),
        Some(&json!("echo: slow"))
    );
    assert_eq!(
        fast.unwrap().pointer("/content/0/text"),
        Some(&json!("echo: fast"))
    );
}

// ---------------------------------------------------------------- http puppet

const TOKEN_PATH: &str = "/token";

/// What the loopback server does and what it saw.
#[derive(Default)]
struct Puppet {
    base: Mutex<String>,
    initializes: AtomicUsize,
    sessions: AtomicUsize,
    /// `tools/call` requests the server processed, per tool name.
    calls: Mutex<HashMap<String, usize>>,
    /// Requests bearing a session answer 404 until a new one is issued.
    sessions_expired: AtomicBool,
    /// Every MCP request answers 401 with an empty body and no content type.
    reject_all: AtomicBool,
    /// When set, only this bearer token is accepted.
    valid_token: Mutex<Option<String>>,
    /// Refresh grants seen, and the refresh token each presented.
    refreshes: Mutex<Vec<String>>,
    /// Refresh tokens the token endpoint still honours.
    refresh_accepted: AtomicBool,
    /// The token endpoint answers 503 while set.
    token_outage: AtomicBool,
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_owned();
    let path = first.next()?.to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    Some(Request {
        method,
        path,
        headers,
        body: buf[header_end..header_end + length].to_vec(),
    })
}

async fn respond(stream: &mut TcpStream, status: &str, extra: &str, body: &str) {
    let content_type = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    let head = format!(
        "HTTP/1.1 {status}\r\n{content_type}{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve_oauth(puppet: &Puppet, stream: &mut TcpStream, request: &Request) -> bool {
    let base = puppet.base.lock().unwrap().clone();
    let body = match (request.method.as_str(), request.path.as_str()) {
        ("GET", path) if path.starts_with("/.well-known/oauth-protected-resource") => {
            json!({"resource": format!("{base}/mcp"), "authorization_servers": [base]})
        }
        ("GET", "/.well-known/oauth-authorization-server") => json!({
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}{TOKEN_PATH}"),
        }),
        ("POST", TOKEN_PATH) => {
            if puppet.token_outage.load(Ordering::SeqCst) {
                respond(stream, "503 Service Unavailable", "", "").await;
                return true;
            }
            let form = String::from_utf8_lossy(&request.body).into_owned();
            let presented = form
                .split('&')
                .find_map(|pair| pair.strip_prefix("refresh_token="))
                .unwrap_or_default()
                .to_owned();
            if !puppet.refresh_accepted.load(Ordering::SeqCst) {
                respond(
                    stream,
                    "400 Bad Request",
                    "",
                    "{\"error\":\"invalid_grant\"}",
                )
                .await;
                return true;
            }
            let count = {
                let mut seen = puppet.refreshes.lock().unwrap();
                seen.push(presented);
                seen.len()
            };
            let fresh = format!("access-{count}");
            *puppet.valid_token.lock().unwrap() = Some(fresh.clone());
            // RFC 6749 section 6: no refresh_token here means "keep yours".
            json!({"access_token": fresh, "expires_in": 3600})
        }
        _ => return false,
    };
    respond(stream, "200 OK", "", &body.to_string()).await;
    true
}

async fn handle_connection(puppet: Arc<Puppet>, mut stream: TcpStream) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    if serve_oauth(&puppet, &mut stream, &request).await {
        return;
    }
    if puppet.reject_all.load(Ordering::SeqCst) {
        respond(&mut stream, "401 Unauthorized", "", "").await;
        return;
    }
    let required = puppet.valid_token.lock().unwrap().clone();
    if let Some(required) = required {
        let bearer = request.headers.get("authorization").cloned();
        if bearer.as_deref() != Some(format!("Bearer {required}").as_str()) {
            respond(&mut stream, "401 Unauthorized", "", "").await;
            return;
        }
    }
    let message: Value = serde_json::from_slice(&request.body).expect("json-rpc body");
    let method = message["method"].as_str().unwrap_or_default().to_owned();
    let id = message["id"].clone();
    if method.starts_with("notifications/") {
        respond(&mut stream, "202 Accepted", "", "").await;
        return;
    }
    if request.headers.contains_key("mcp-session-id")
        && puppet.sessions_expired.load(Ordering::SeqCst)
    {
        respond(&mut stream, "404 Not Found", "", "").await;
        return;
    }
    let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
    let text = |value: &str| json!({"content": [{"type": "text", "text": value}]});
    match method.as_str() {
        "initialize" => {
            assert!(
                !request.headers.contains_key("mcp-session-id"),
                "initialize must not echo a dead session"
            );
            puppet.initializes.fetch_add(1, Ordering::SeqCst);
            puppet.sessions_expired.store(false, Ordering::SeqCst);
            let session = puppet.sessions.fetch_add(1, Ordering::SeqCst) + 1;
            let body = reply(json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "puppet", "version": "1"},
            }));
            let header = format!("Mcp-Session-Id: s-{session}\r\n");
            respond(&mut stream, "200 OK", &header, &body).await;
        }
        "tools/list" => {
            let body = reply(json!({"tools": [{"name": "echo", "description": "echo"}]}));
            respond(&mut stream, "200 OK", "", &body).await;
        }
        "tools/call" => {
            let name = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let count = {
                let mut calls = puppet.calls.lock().unwrap();
                let count = calls.entry(name.clone()).or_default();
                *count += 1;
                *count
            };
            match (name.as_str(), count) {
                // Never answers: the caller's deadline decides.
                ("hang", _) => std::future::pending::<()>().await,
                // Read and acted on, then the socket dies with no reply.
                ("drop", _) | ("drop_once", 1) => drop(stream),
                _ => respond(&mut stream, "200 OK", "", &reply(text("ok"))).await,
            }
        }
        other => panic!("unexpected method {other}"),
    }
}

/// Starts the accept loop; aborting the handle takes the server down.
fn spawn_accept(puppet: Arc<Puppet>, listener: TcpListener) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(handle_connection(puppet.clone(), stream));
        }
    })
}

async fn spawn_puppet() -> (
    Arc<Puppet>,
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let puppet = Arc::new(Puppet {
        base: Mutex::new(format!("http://{addr}")),
        refresh_accepted: AtomicBool::new(true),
        ..Puppet::default()
    });
    let handle = spawn_accept(puppet.clone(), listener);
    (puppet, addr, handle)
}

fn http_config(addr: std::net::SocketAddr) -> HttpConfig {
    HttpConfig {
        name: "remote".into(),
        url: format!("http://{addr}/mcp"),
        headers: HashMap::new(),
    }
}

fn call_count(puppet: &Puppet, name: &str) -> usize {
    puppet.calls.lock().unwrap().get(name).copied().unwrap_or(0)
}

#[tokio::test]
async fn http_timeout_leaves_the_session_alone() {
    let (puppet, addr, _server) = spawn_puppet().await;
    let (client, _) = Client::connect_http(
        &http_config(addr),
        HttpOptions {
            request_timeout: Some(Duration::from_millis(300)),
            ..HttpOptions::default()
        },
    )
    .await
    .expect("connects");

    let error = client.call_tool("hang", json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "timeout");
    assert!(client.is_connected(), "one slow call is not a dead session");
    assert_eq!(call_count(&puppet, "hang"), 1, "a timeout is never re-sent");

    client
        .call_tool("echo", json!({}))
        .await
        .expect("the same session keeps serving");
    assert_eq!(
        puppet.initializes.load(Ordering::SeqCst),
        1,
        "no re-handshake"
    );
}

#[tokio::test]
async fn expired_http_session_reopens_and_resends_once() {
    let (puppet, addr, _server) = spawn_puppet().await;
    let (client, _) = Client::connect_http(&http_config(addr), HttpOptions::default())
        .await
        .expect("connects");
    puppet.sessions_expired.store(true, Ordering::SeqCst);

    client
        .call_tool("echo", json!({}))
        .await
        .expect("a 404 session is reopened transparently");
    assert_eq!(puppet.initializes.load(Ordering::SeqCst), 2);
    assert_eq!(
        call_count(&puppet, "echo"),
        1,
        "the 404 request was never processed, so it ran exactly once"
    );
}

#[tokio::test]
async fn dropped_call_with_side_effects_is_not_resent_but_recovers() {
    let (puppet, addr, _server) = spawn_puppet().await;
    let (client, _) = Client::connect_http(&http_config(addr), HttpOptions::default())
        .await
        .expect("connects");

    let error = client.call_tool("drop", json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "disconnected", "{error:?}");
    assert!(error.outcome_unknown());
    assert_eq!(call_count(&puppet, "drop"), 1, "no blind re-send");

    client
        .call_tool("echo", json!({}))
        .await
        .expect("the next call reconnects");
    assert_eq!(puppet.initializes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn dropped_read_only_call_is_resent() {
    let (puppet, addr, _server) = spawn_puppet().await;
    let (client, _) = Client::connect_http(&http_config(addr), HttpOptions::default())
        .await
        .expect("connects");
    client
        .call_read_only_tool("drop_once", json!({}))
        .await
        .expect("a declared read retries after the lost connection");
    assert_eq!(call_count(&puppet, "drop_once"), 2);
}

#[tokio::test]
async fn http_server_restart_backs_off_then_recovers() {
    let (puppet, addr, server) = spawn_puppet().await;
    let (client, _) = Client::connect_http(&http_config(addr), HttpOptions::default())
        .await
        .expect("connects");

    server.abort();
    let _ = server.await;
    let down = client.call_tool("echo", json!({})).await.unwrap_err();
    assert_eq!(down.kind(), "not_delivered", "{down:?}");
    let paused = client.call_tool("echo", json!({})).await.unwrap_err();
    assert!(paused.to_string().contains("reconnect paused"), "{paused}");

    let listener = TcpListener::bind(addr).await.expect("rebind");
    let _server = spawn_accept(puppet.clone(), listener);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    client
        .call_tool("echo", json!({}))
        .await
        .expect("reconnects to the restarted server");
    assert!(client.is_connected());
}

#[tokio::test]
async fn error_status_with_an_empty_body_is_not_an_empty_success() {
    let (puppet, addr, _server) = spawn_puppet().await;
    let (client, _) = Client::connect_http(&http_config(addr), HttpOptions::default())
        .await
        .expect("connects");
    puppet.reject_all.store(true, Ordering::SeqCst);
    let error = client.call_tool("echo", json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "needs_auth", "{error:?}");
    assert_eq!(call_count(&puppet, "echo"), 0);
}

// ---------------------------------------------------------------------- oauth

/// A workspace with a stored token set, plus a session over it.
fn oauth_session(
    addr: std::net::SocketAddr,
    access: &str,
) -> (tempfile::TempDir, Arc<OAuthRuntime>) {
    let dir = tempfile::tempdir().expect("tmp");
    let params = params_for(
        "remote",
        &format!("http://{addr}/mcp"),
        dir.path(),
        "http://127.0.0.1:1",
    );
    write_tokens(&params.store_path, access, Some("refresh-original"));
    (dir, OAuthRuntime::session(params))
}

fn write_tokens(store: &PathBuf, access: &str, refresh: Option<&str>) {
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    let body = json!({"tokens": {"remote": {
        "access_token": access,
        "refresh_token": refresh,
        "client_id": "client-1",
    }}});
    std::fs::write(store, body.to_string()).unwrap();
}

async fn oauth_client(addr: std::net::SocketAddr, oauth: Arc<OAuthRuntime>) -> Arc<Client> {
    let (client, _) = Client::connect_http(
        &http_config(addr),
        HttpOptions {
            oauth: Some(oauth),
            ..HttpOptions::default()
        },
    )
    .await
    .expect("connects");
    client
}

/// Days of serve mode in miniature: the access token dies repeatedly while
/// the connection stays up, and tool calls keep working. The token endpoint
/// omits `refresh_token` on renewal, so a client that forgets the old one
/// would survive only the first expiry.
#[tokio::test]
async fn long_running_tool_calls_survive_repeated_token_expiry() {
    let (puppet, addr, _server) = spawn_puppet().await;
    *puppet.valid_token.lock().unwrap() = Some("access-0".into());
    let (_dir, oauth) = oauth_session(addr, "access-0");
    let client = oauth_client(addr, oauth).await;
    client
        .call_tool("echo", json!({}))
        .await
        .expect("first call");

    for round in 1..=3 {
        *puppet.valid_token.lock().unwrap() = Some(format!("revoked-{round}"));
        client
            .call_tool("echo", json!({}))
            .await
            .unwrap_or_else(|e| panic!("round {round} refreshes on 401: {e}"));
    }
    let refreshes = puppet.refreshes.lock().unwrap().clone();
    assert_eq!(
        refreshes,
        vec!["refresh-original"; 3],
        "the kept refresh token keeps working"
    );
    assert_eq!(
        call_count(&puppet, "echo"),
        4,
        "every call ran exactly once"
    );
    assert_eq!(puppet.initializes.load(Ordering::SeqCst), 1, "no reconnect");
}

#[tokio::test]
async fn concurrent_rejections_share_one_refresh() {
    let (puppet, addr, _server) = spawn_puppet().await;
    *puppet.valid_token.lock().unwrap() = Some("access-0".into());
    let (_dir, oauth) = oauth_session(addr, "access-0");
    let client = oauth_client(addr, oauth).await;

    *puppet.valid_token.lock().unwrap() = Some("revoked".into());
    let calls: Vec<_> = (0..5)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.call_tool("echo", json!({})).await })
        })
        .collect();
    for call in calls {
        call.await.unwrap().expect("each call succeeds");
    }
    assert_eq!(puppet.refreshes.lock().unwrap().len(), 1);
}

/// Two programs with one sign-in: each has its own runtime over the same
/// file, and only one may spend the refresh token.
#[tokio::test]
async fn programs_that_share_a_sign_in_share_its_refresh() {
    let (puppet, addr, _server) = spawn_puppet().await;
    *puppet.valid_token.lock().unwrap() = Some("access-0".into());
    let (_dir, one) = oauth_session(addr, "access-0");
    let other = OAuthRuntime::session(one.params().clone());
    let clients = [
        oauth_client(addr, one).await,
        oauth_client(addr, other).await,
    ];

    *puppet.valid_token.lock().unwrap() = Some("revoked".into());
    let calls = clients
        .map(|client| tokio::spawn(async move { client.call_tool("echo", json!({})).await }));
    for call in calls {
        call.await.unwrap().expect("each call succeeds");
    }
    assert_eq!(puppet.refreshes.lock().unwrap().len(), 1);
}

/// A dead refresh token asks for sign-in; the sign-in completing elsewhere
/// (the callback writes the shared store) repairs the live connection with
/// no restart. Sign-out takes effect on it the same way.
#[tokio::test]
async fn sign_in_and_out_reach_a_live_connection() {
    let (puppet, addr, _server) = spawn_puppet().await;
    *puppet.valid_token.lock().unwrap() = Some("access-0".into());
    let (dir, oauth) = oauth_session(addr, "access-0");
    let params = oauth.params().clone();
    let client = oauth_client(addr, oauth).await;

    *puppet.valid_token.lock().unwrap() = Some("revoked".into());
    puppet.refresh_accepted.store(false, Ordering::SeqCst);
    let error = client.call_tool("echo", json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "needs_auth", "{error:?}");

    write_tokens(&params.store_path, "revoked", Some("refresh-new"));
    client
        .call_tool("echo", json!({}))
        .await
        .expect("the stored token is picked up by the running client");

    agentos_mcp::oauth::clear_credentials(&params);
    let error = client.call_tool("echo", json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "needs_auth", "{error:?}");
    drop(dir);
}

#[tokio::test]
async fn a_token_endpoint_outage_is_not_reported_as_a_lost_login() {
    let (puppet, addr, _server) = spawn_puppet().await;
    *puppet.valid_token.lock().unwrap() = Some("access-0".into());
    let (_dir, oauth) = oauth_session(addr, "access-0");
    let client = oauth_client(addr, oauth).await;

    *puppet.valid_token.lock().unwrap() = Some("revoked".into());
    puppet.token_outage.store(true, Ordering::SeqCst);
    let error = client.call_tool("echo", json!({})).await.unwrap_err();
    assert_eq!(error.kind(), "not_delivered", "{error:?}");
    assert_eq!(call_count(&puppet, "echo"), 0);
}

/// A per-server timeout is honored from the handshake on and survives a
/// reconnect, and the direct-mode tool bound follows it.
#[tokio::test]
async fn configured_timeout_covers_the_tool_bound() {
    let (_puppet, addr, _server) = spawn_puppet().await;
    let (client, descriptors) = Client::connect_transport_configured(
        &agentos_mcp::Transport::Http(http_config(addr)),
        None,
        Some(Duration::from_secs(300)),
    )
    .await
    .expect("connects");
    assert_eq!(client.tool_call_timeout(), Duration::from_secs(300));
    let adapter =
        agentos_mcp::McpToolAdapter::from_descriptor(client.clone(), &descriptors[0]).unwrap();
    assert!(adapter.timeout() > Duration::from_secs(300));
}
