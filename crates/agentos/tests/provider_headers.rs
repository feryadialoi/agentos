//! Provider extra headers: the OpenCode Go gateway requires a stable
//! `x-opencode-session` header; `headers` entries from agentos.jsonc are
//! attached to every request, and the routing header is injected
//! automatically for that gateway when the operator did not declare one.

use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use tokio::net::TcpListener;

use agentos::config::{ProviderEntry, ProviderKind, construct_provider};
use agentos_core::model::ModelRequest;
use agentos_core::prelude::*;

/// Spawns a one-shot HTTP catcher: responds `200` with an empty chat
/// stream payload and records the request headers into shared storage.
/// The catcher does not keep the connection alive; the caller polls the
/// shared storage for the recorded headers rather than awaiting the task.
async fn capture_server(seen: Arc<std::sync::Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind localhost");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (stream, _) = listener.accept().await.expect("accept");
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader
            .read_line(&mut request_line)
            .await
            .expect("request line");
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                break;
            }
            headers.push(line.trim().to_owned());
        }
        *seen.lock().expect("lock") = headers;
        // Minimal SSE response, then close so the client does not wait
        // on a pooled keep-alive connection.
        let _ = reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"message\":{\"content\":\"ok\"}}]}\r\ndata: [DONE]\r\n\r\n").await;
        let _ = reader.get_mut().shutdown().await;
    });
    format!("http://127.0.0.1:{port}/v1")
}

/// Waits until the catcher has recorded headers (bounded, so a provider
/// that silently fails surfaces as a test timeout with a clear message).
async fn wait_for_headers(seen: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        {
            let guard = seen.lock().expect("lock");
            if !guard.is_empty() {
                return guard.clone();
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("capture server never received a request");
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn run_model(provider: &Arc<dyn Provider>) {
    let request = ModelRequest {
        model: "m".to_owned(),
        system: None,
        messages: vec![agentos_core::Message::user_text("hi")],
        tools: vec![],
        max_output_tokens: 8,
        temperature: None,
        effort: None,
    };
    // `complete_stream` resolves to the stream; await it so the HTTP
    // request is issued, then swallow stream errors (the terse SSE body
    // is not a valid provider payload).
    let stream = provider.complete_stream(request);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut stream = match tokio::time::timeout(std::time::Duration::from_secs(5), stream).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            println!("complete_stream failed early: {error:?}");
            return;
        }
        Err(_) => {
            println!("complete_stream timed out");
            return;
        }
    };
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await {
            Ok(Some(_chunk)) => {}
            Ok(None) => {
                println!("stream ended");
                break;
            }
            Err(_) => {
                println!("next() timed out");
                break;
            }
        }
    }
    println!("stream poll loop ended");
}

#[tokio::test]
async fn declared_headers_are_attached() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let base_url = capture_server(seen.clone()).await;

    let mut headers = HashMap::new();
    headers.insert(
        "x-opencode-session".to_owned(),
        "fixed-session-id".to_owned(),
    );
    let entry = ProviderEntry {
        kind: Some(ProviderKind::OpenAiCompatible),
        base_url: Some(base_url),
        api_key_env: None,
        api_key: None,
        headers: Some(headers),
        capabilities: None,
        command: None,
    };
    let provider = construct_provider("opencode", &entry).expect("provider");
    run_model(&provider).await;

    let headers = wait_for_headers(&seen).await;
    assert!(
        headers.iter().any(|h| h
            .to_ascii_lowercase()
            .starts_with("x-opencode-session: fixed-session-id")),
        "declared session header missing from: {headers:?}"
    );
}

#[tokio::test]
async fn non_gateway_endpoints_are_not_injected() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let base_url = capture_server(seen.clone()).await;

    // Operator declares headers but no session header; the injection
    // only applies to opencode.ai endpoints (host here is 127.0.0.1),
    // so nothing extra should appear.
    let mut headers = HashMap::new();
    headers.insert("x-routing".to_owned(), "r-1".to_owned());
    let entry = ProviderEntry {
        kind: Some(ProviderKind::OpenAiCompatible),
        base_url: Some(base_url),
        api_key_env: None,
        api_key: None,
        headers: Some(headers),
        capabilities: None,
        command: None,
    };
    let provider = construct_provider("plain", &entry).expect("provider");
    run_model(&provider).await;

    let headers = wait_for_headers(&seen).await;
    assert!(
        headers
            .iter()
            .any(|h| h.to_ascii_lowercase().starts_with("x-routing: r-1")),
        "custom routing header missing from: {headers:?}"
    );
    assert!(
        !headers
            .iter()
            .any(|h| h.to_ascii_lowercase().starts_with("x-opencode-session")),
        "injection must not apply to non-opencode endpoints: {headers:?}"
    );
}
