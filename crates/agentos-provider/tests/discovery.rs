//! Wire-level tests over a deterministic local HTTP server: provider
//! initialization from real endpoints, model discovery, capability
//! distinction. No live API access; everything listens on localhost.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use agentos_core::provider::{Capabilities, Provider};
use agentos_provider::anthropic::Secret;
use agentos_provider::{AnthropicConfig, AnthropicProvider, OpenAiConfig, OpenAiProvider};

/// Serves one scripted request: responds with `status` and `body` after
/// first asserting the request `contains` the expected fragments.
/// Returns an acceptor; pass `None` fragments to accept anything.
fn serve_one_scripted_response(
    status: u16,
    body: &'static str,
    expect_contains: Option<&'static [&'static str]>,
) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0u8; 65536];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        if let Some(fragments) = expect_contains {
            for fragment in fragments {
                assert!(
                    request.contains(fragment),
                    "request missing {fragment:?}: {request}"
                );
            }
        }
        let reason = if status == 200 {
            "OK"
        } else if status == 404 {
            "Not Found"
        } else {
            "Error"
        };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    addr
}

#[tokio::test]
async fn openai_discovery_lists_models() {
    let addr = serve_one_scripted_response(
        200,
        r#"{"object":"list","data":[{"id":"gpt-5","object":"model"},{"id":"gpt-4.1-mini","object":"model"}]}"#,
        Some(&["GET /v1/models", "Bearer sk-test"]),
    );
    let provider = OpenAiProvider::new(OpenAiConfig {
        api_key: "sk-test".into(),
        base_url: format!("http://{addr}/v1"),
        ..OpenAiConfig::default()
    })
    .expect("providerconstructed");

    let models = provider.list_models().await.expect("discovery");
    assert_eq!(models, vec!["gpt-5", "gpt-4.1-mini"]);
}

#[tokio::test]
async fn openai_discovery_404_is_actionable() {
    let addr = serve_one_scripted_response(404, r#"{"error":"no inventory"}"#, None);
    let provider = OpenAiProvider::new(OpenAiConfig {
        base_url: format!("http://{addr}/v1"),
        ..OpenAiConfig::default()
    })
    .expect("provider constructed");
    let error = provider.list_models().await.unwrap_err().to_string();
    assert!(error.contains("model inventory"), "{error}");
    assert!(error.contains("404"), "{error}");
}

#[tokio::test]
async fn anthropic_discovery_lists_models_with_credential_headers() {
    let addr = serve_one_scripted_response(
        200,
        r#"{"data":[{"id":"claude-sonnet-4-5","type":"model"}]}"#,
        Some(&[
            "GET /v1/models",
            "x-api-key: sk-ant-test",
            "anthropic-version:",
        ]),
    );
    let provider = AnthropicProvider::new(AnthropicConfig {
        api_key: Secret::new("sk-ant-test"),
        base_url: format!("http://{addr}"),
        connect_timeout: Duration::from_secs(2),
        ..AnthropicConfig::default()
    })
    .expect("provider constructed");

    let models = provider.list_models().await.expect("discovery");
    assert_eq!(models, vec!["claude-sonnet-4-5"]);
}

#[test]
fn named_instances_carry_distinct_capability_contexts() {
    // First-party openai: verified defaults, model discovery available.
    let verified = OpenAiProvider::new(OpenAiConfig::default()).expect("openai");
    let caps = verified.capabilities();
    assert!(caps.verified && caps.tool_calling && caps.model_discovery);

    // Compatible gateway: assumptions, no discovery assumption.
    let assumed = OpenAiProvider::new(OpenAiConfig {
        name: "ollama".into(),
        base_url: "http://localhost:11434/v1".into(),
        ..OpenAiConfig::default()
    })
    .expect("compatible");
    let caps = assumed.capabilities();
    assert!(!caps.verified, "assumptions are labelled");
    assert!(!caps.model_discovery, "no inventory assumption");
    assert!(caps.tool_calling, "protocol-shape assumption retained");
    assert_eq!(verified.name(), "openai");
    assert_eq!(assumed.name(), "ollama");

    // Anthropic first-party defaults.
    let anthropic = AnthropicProvider::from_key("k").expect("anthropic");
    let caps: Capabilities = anthropic.capabilities();
    assert!(caps.verified && caps.tool_calling && caps.model_discovery);
    assert_eq!(anthropic.name(), "anthropic");
}

#[tokio::test]
async fn connect_timeout_rejects_silent_failures_only() {
    // Provider construction is local-only: no network happens until a
    // request. A routing-black-hole address must fail as Network.
    let provider = OpenAiProvider::new(OpenAiConfig {
        base_url: "http://127.0.0.1:9/v1".into(), // discard port: nothing listens
        connect_timeout: Duration::from_millis(200),
        ..OpenAiConfig::default()
    })
    .expect("construction must not touch the network");
    let error = provider.list_models().await.unwrap_err().to_string();
    assert!(
        error.contains("network") || error.contains("connection"),
        "expected network error, got {error}"
    );
}
