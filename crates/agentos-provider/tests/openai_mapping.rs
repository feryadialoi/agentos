//! Frame-level tests of the OpenAI-compatible mapping, mirroring the
//! Anthropic accumulator tests: no live network involved.

use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::{ModelRequest, ProviderEvent, StopReason};
use agentos_provider::openai::frame_helpers_for_tests::*;

#[test]
fn assembles_tool_use_and_text_from_chunks() {
    let frames = concat!(
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_9\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"x.txt\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\n\n",
        "data: [DONE]\n\n",
    );

    let (events, errors) = feed_frames(frames);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");

    let completed = events
        .into_iter()
        .filter_map(|item| item.ok())
        .find_map(|event| match event {
            ProviderEvent::Completed(response) => Some(response),
            _ => None,
        })
        .expect("completed event");

    assert_eq!(completed.stop_reason, StopReason::ToolUse);
    assert_eq!(completed.usage.input_tokens, 11);
    assert_eq!(completed.usage.output_tokens, 7);
    assert_eq!(completed.text(), "Hello");
    let uses = completed.tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].0, "call_9");
    assert_eq!(uses[0].1, "read_file");
    assert_eq!(uses[0].2, serde_json::json!({"path": "x.txt"}));
}

#[test]
fn request_body_maps_tool_results_and_tools() {
    let request = ModelRequest {
        model: "llama3".into(),
        system: Some("system prompt".into()),
        messages: vec![
            Message::user_text("hi"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "tool".into(),
                input: serde_json::json!({"a": 1}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "result".into(),
                is_error: false,
            }]),
        ],
        tools: vec![agentos_core::model::ToolDefinition {
            name: "t".into(),
            description: "d".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }],
        max_output_tokens: 128,
        temperature: Some(0.4),
    };

    let body = build_request_body(&request);
    assert_eq!(body["model"], "llama3");
    assert_eq!(body["max_tokens"], 128);
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][1]["role"], "user");
    assert_eq!(
        body["messages"][2]["tool_calls"][0]["function"]["name"],
        "tool"
    );
    assert_eq!(
        body["messages"][2]["tool_calls"][0]["function"]["arguments"],
        "{\"a\":1}"
    );
    assert_eq!(body["messages"][3]["role"], "tool");
    assert_eq!(body["messages"][3]["tool_call_id"], "call_1");
    assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    assert_eq!(body["tool_choice"], "auto");
}

#[test]
fn maps_error_classifications() {
    let frames = "data: {\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}\n\n";
    let (_events, errors) = feed_frames(frames);
    assert!(matches!(
        errors.first(),
        Some(agentos_core::provider::ProviderError::RateLimited { .. })
    ));
}
