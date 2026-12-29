//! Live integration test against the real OpenCode Go gateway.
//!
//! Runs only when `AGENTOS_OPENCODE_GO_API_KEY` is present (the
//! user-global `agentos.jsonc` points `opencode`/`glm-5.3-flash` at
//! this gateway via `apiKeyEnv`); without the env it exits fast with a
//! notice so credential-less CI stays green.
//!
//! Validates the original production failure end-to-end: stream a
//! model response that forces a tool call through the gateway and
//! assert the tool-call arguments arrive, assemble, and parse as valid
//! JSON — the path that previously died with "malformed tool input
//! JSON (expected value at line 1 column 1)".

use std::time::Duration;

use futures::StreamExt;

use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::{ModelRequest, ProviderEvent, ToolDefinition};
use agentos_core::provider::Provider;
use agentos_provider::OpenAiProvider;
use agentos_provider::openai::OpenAiConfig;

const DEFAULT_BASE_URL: &str = "https://opencode.ai/zen/go/v1";
const MODEL: &str = "glm-5.3-flash";

fn credentials() -> Option<(String, String)> {
    let api_key = std::env::var("AGENTOS_OPENCODE_GO_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())?;
    let base_url = {
        match std::env::var("AGENTOS_OPENCODE_GO_BASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
        {
            Some(url) => url,
            None => DEFAULT_BASE_URL.to_owned(),
        }
    };
    Some((api_key, base_url))
}

#[tokio::test]
async fn live_gateway_streams_and_parses_tool_call_input() {
    let Some((api_key, base_url)) = credentials() else {
        eprintln!(
            "skipping: AGENTOS_OPENCODE_GO_API_KEY is not set; \
             live-gateway coverage requires the real credentials"
        );
        return;
    };

    // The OpenCode Go gateway routes per session: without the
    // `x-opencode-session` header it rejects the request outright.
    // Mirrors the config layer: env override, else a stable value.
    let extra_headers = if base_url.contains("opencode.ai") {
        let session = std::env::var("AGENTOS_OPENCODE_SESSION")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "agentos-live-test-static-session".to_owned());
        vec![("x-opencode-session".to_owned(), session)]
    } else {
        Vec::new()
    };

    let provider = OpenAiProvider::new(OpenAiConfig {
        name: "opencode".into(),
        api_key,
        base_url,
        connect_timeout: Duration::from_secs(15),
        stream_idle_timeout: Duration::from_secs(120),
        extra_headers,
        ..Default::default()
    })
    .expect("provider builds");

    let request = ModelRequest {
        model: MODEL.into(),
        system: Some(
            "You are a file inspection agent. Always satisfy exactly one \
             request by calling a tool; never answer in plain text."
                .into(),
        ),
        messages: vec![Message::user_text(
            "Call the read_file tool on README.md and nothing else.",
        )],
        tools: vec![ToolDefinition {
            name: "read_file".into(),
            description: "Read a UTF-8 text file at a workspace-relative path.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        }],
        max_output_tokens: 1024,
        temperature: Some(0.0),
        effort: None,
    };

    let mut stream = provider
        .complete_stream(request)
        .await
        .expect("first turn must connect and stream");

    let mut completed: Option<agentos_core::model::ModelResponse> = None;
    let mut tool_uses = 0;
    while let Some(event) = stream.next().await {
        match event {
            Ok(ProviderEvent::ToolUseStarted { name, id, .. }) => {
                tool_uses += 1;
                assert!(!name.is_empty(), "tool call must carry a tool name");
                assert!(!id.is_empty(), "tool call must carry a call id");
            }
            Ok(ProviderEvent::Completed(response)) => completed = Some(*response),
            Ok(_) => continue,
            Err(err) => panic!("real gateway stream failed: {err:?}"),
        }
    }

    let response = completed.expect("stream must end with a Completed event");
    for block in &response.content {
        match block {
            ContentBlock::ToolUse { name, input, .. } => {
                tool_uses += 1;
                assert!(!name.is_empty());
                assert!(
                    input.is_object(),
                    "tool input must parse into a JSON object, got: {input}"
                );
            }
            ContentBlock::Image { .. } => {} // not produced in this fixture
            ContentBlock::Text { text } => {
                assert!(text.len() <= 8_000, "unexpected oversized text");
            }
            ContentBlock::ToolResult { .. } => {
                panic!("a first-turn provider response must not contain tool results")
            }
        }
    }
    assert!(
        tool_uses > 0,
        "the forced-tool prompt must produce at least one tool call; \
         a completed run with no call means the gateway ignored tools \
         or the model drifted — rerun before diagnosing"
    );
    // Any `input` in a Completed response has already been through
    // `parse_tool_input`; the assertions above pin the contract the
    // executor depends on.
}
