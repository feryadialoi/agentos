//! End-to-end streaming against a local HTTP server replaying the
//! live gateway failure shape.
//!
//! The frame-level tests in `openai_mapping.rs` drive `handle_event`
//! directly; this file exercises the full transport — reqwest stream,
//! SSE decoding, the multi-event `ready` queue, and the accumulator —
//! by sending the response body in separate writes, one SSE event per
//! write, the way the failing gateway batched its tool-call entries.

use std::time::Duration;

use futures::StreamExt;

use agentos_core::message::Message;
use agentos_core::model::{ModelRequest, ProviderEvent, StopReason, ToolDefinition};
use agentos_core::provider::{Provider, ProviderError};
use agentos_provider::OpenAiProvider;
use agentos_provider::openai::OpenAiConfig;

/// The live failure shape: two tool calls open in a single SSE event,
/// each carrying a partial argument; completion fragments arrive in a
/// single later event; then finish + `[DONE]`. Every old-code defect
/// (fragments dropped on open, delta-batch entries dropped by the
/// early return) produced a non-JSON assembled string and a hard
/// "malformed tool input JSON" protocol failure for the run.
const SSE_BODY: &str = concat!(
    r#"data: {"choices":[{"delta":{"role":"assistant","content":"He"}}]}"#,
    "\n\n",
    r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}},{"index":1,"id":"call_b","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
    "\n\n",
    r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Cargo.toml\"}"}},{"index":1,"function":{"arguments":"\"README.md\"}"}}]}}]}"#,
    "\n\n",
    r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
    "\n\n",
    "data: [DONE]",
    "\n\n",
);

/// Serves exactly one POST /chat/completions, streaming the body in
/// per-event writes so the decoder and event queue work across wire
/// boundaries. Takes ownership of the pre-bound listener so the port
/// is reserved exactly once.
async fn serve_reply(listener: tokio::net::TcpListener) {
    let (mut socket, _) = listener.accept().await.expect("accept");
    socket.set_nodelay(true).expect("nodelay");

    // Drain the request until its Content-Length bytes are consumed,
    // so the client sees a well-formed exchange end to end.
    let request = read_http_request(&mut socket).await;
    let path = request.split_whitespace().nth(1).unwrap_or_default();
    assert_eq!(
        path, "/v1/chat/completions",
        "unexpected request path: {request}"
    );

    let header = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        SSE_BODY.len()
    );
    socket.write_all(header.as_bytes()).await.expect("header");
    for line in sse_events(SSE_BODY) {
        socket.write_all(line.as_bytes()).await.expect("sse event");
    }
}

/// Splits the body back into the individual `data: ...` SSE events so
/// each one is a separate wire write.
fn sse_events(body: &str) -> Vec<String> {
    body.split("\n\n")
        .filter(|entry| !entry.is_empty())
        .map(|entry| format!("{entry}\n\n"))
        .collect()
}

/// Reads request headers plus the full JSON body.
async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&buf).to_string();
        if let Some(headers_end) = text.find("\r\n\r\n") {
            let header_text = &text[..headers_end];
            let declared: usize = header_text
                .lines()
                .filter_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())?
                })
                .next()
                .unwrap_or(0);
            let received = buf.len() - headers_end - 4;
            if received >= declared && declared > 0 {
                return text;
            }
        }
        let read = socket.read(&mut chunk).await.expect("request read");
        if read == 0 {
            return String::from_utf8_lossy(&buf).to_string();
        }
        buf.extend_from_slice(&chunk[..read]);
    }
}

use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn gateway_stream_replaying_live_shape_yields_intact_tool_uses() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();

    let server = tokio::spawn(serve_reply(listener));

    let provider = OpenAiProvider::new(OpenAiConfig {
        name: "gateway".into(),
        api_key: "test".into(),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        connect_timeout: Duration::from_secs(5),
        stream_idle_timeout: Duration::from_secs(10),
        ..Default::default()
    })
    .expect("provider");

    let request = ModelRequest {
        model: "glm-5.3-flash".into(),
        system: None,
        messages: vec![Message::user_text("list two files")],
        tools: vec![ToolDefinition {
            name: "read_file".into(),
            description: "read a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }],
        max_output_tokens: 256,
        temperature: None,
        effort: None,
    };

    let mut stream = provider.complete_stream(request).await.expect("stream");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    server.await.expect("server task");

    for event in &events {
        assert!(
            event.is_ok(),
            "transport error inside the stream: {event:?}"
        );
    }
    let starts = events
        .iter()
        .filter_map(|event| event.as_ref().ok())
        .filter(|event| matches!(event, ProviderEvent::ToolUseStarted { .. }))
        .count();
    assert_eq!(starts, 2, "both parallel calls must emit start events");

    let completed = events
        .into_iter()
        .filter_map(Result::ok)
        .find_map(|event| match event {
            ProviderEvent::Completed(response) => Some(response),
            _ => None,
        })
        .expect("completed event");

    assert_eq!(completed.stop_reason, StopReason::ToolUse);
    assert_eq!(completed.text(), "He");
    let uses = completed.tool_uses();
    assert_eq!(
        uses.len(),
        2,
        "both parallel calls must survive the transport"
    );
    assert_eq!(uses[0].1, "read_file");
    assert_eq!(uses[0].2, serde_json::json!({"path": "Cargo.toml"}));
    assert_eq!(uses[1].1, "read_file");
    assert_eq!(uses[1].2, serde_json::json!({"path": "README.md"}));
}

/// Serves a stream that ends without `[DONE]`: transport EOF is the
/// only termination signal. `include_finish_reason` toggles whether a
/// finish_reason event arrived before the cutoff.
async fn serve_truncated(listener: tokio::net::TcpListener, include_finish_reason: bool) {
    use tokio::io::AsyncWriteExt;
    let (mut socket, _) = listener.accept().await.expect("accept");
    socket.set_nodelay(true).expect("nodelay");

    let request = read_http_request(&mut socket).await;
    let path = request.split_whitespace().nth(1).unwrap_or_default();
    assert_eq!(
        path, "/v1/chat/completions",
        "unexpected request path: {request}"
    );

    let mut body = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read_file","arguments":"{\"path\": \"x.rs\", \"note\": \"cut"}}]}}]}"#.to_owned();
    body.push_str("\n\n");
    if include_finish_reason {
        body.push_str(r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#);
        body.push_str("\n\n");
    }
    let header = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(header.as_bytes()).await.expect("header");
    socket.write_all(body.as_bytes()).await.expect("body");
    // Dropping the socket ends the byte stream without `[DONE]`.
}

async fn collect_truncated_events(
    include_finish_reason: bool,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = tokio::spawn(serve_truncated(listener, include_finish_reason));

    let provider = OpenAiProvider::new(OpenAiConfig {
        name: "gateway".into(),
        api_key: "test".into(),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        connect_timeout: Duration::from_secs(5),
        stream_idle_timeout: Duration::from_secs(10),
        ..Default::default()
    })
    .expect("provider");

    let request = ModelRequest {
        model: "glm-5.3-flash".into(),
        system: None,
        messages: vec![Message::user_text("read a file")],
        tools: vec![ToolDefinition {
            name: "read_file".into(),
            description: "read a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }],
        max_output_tokens: 256,
        temperature: None,
        effort: None,
    };

    let mut stream = provider.complete_stream(request).await.expect("stream");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    server.await.expect("server task");
    events
}

#[tokio::test]
async fn stream_ended_without_finish_reason_yields_protocol_error() {
    // Regression of the truncation taxonomy: an EOF'd stream with
    // partial tool args and NO finish_reason must end in a typed
    // Protocol error, not a silent stop or a fabricated completion.
    let events = collect_truncated_events(false).await;

    assert!(
        !events
            .iter()
            .any(|item| matches!(item, Ok(ProviderEvent::Completed(_)))),
        "truncated stream must not fabricate a Completed event"
    );
    let err = events
        .iter()
        .filter_map(|item| item.as_ref().err())
        .find(|e| matches!(e, ProviderError::Protocol(_)))
        .expect("a protocol error is expected");
    assert!(
        err.to_string().contains("stream ended before completion"),
        "{err}"
    );
}

#[tokio::test]
async fn truncated_args_with_finish_reason_completes_with_repaired_input() {
    // EOF-truncated arguments but the finish_reason arrived: the run
    // completes with the repaired (provider-sent-bytes-only) tool
    // input instead of failing entirely.
    let events = collect_truncated_events(true).await;

    for item in &events {
        assert!(item.is_ok(), "recovery must not fail the run: {item:?}");
    }
    let uses = events
        .into_iter()
        .filter_map(Result::ok)
        .find_map(|event| match event {
            ProviderEvent::Completed(response) => Some(*response),
            _ => None,
        })
        .expect("completed event")
        .tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(
        uses[0].2,
        serde_json::json!({"path": "x.rs", "note": "cut"}),
        "repaired input contains only provider-sent bytes"
    );
}
