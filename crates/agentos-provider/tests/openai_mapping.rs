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
fn parallel_tool_calls_in_one_chunk_all_survive() {
    // Regression: a chunk carrying several complete tool-call entries
    // used to hand back only the first (the handler returned inside the
    // loop), dropping the rest — the gateway that batches parallel
    // calls into one event produced empty-name calls and mangled
    // argument assembly downstream.
    let mut frame = String::from("data: {\"choices\":[{\"delta\":{\"tool_calls\":[");
    frame.push_str(
        r#"{"index":0,"id":"call_a","type":"function","function":{"name":"read_file","arguments":"{\"path\": \"Cargo.toml\"}"}}"#,
    );
    frame.push_str(",");
    frame.push_str(
        r#"{"index":1,"id":"call_b","type":"function","function":{"name":"read_file","arguments":"{\"path\": \"README.md\"}"}}"#,
    );
    frame.push_str("]}}]}\n\ndata: [DONE]\n\n");

    let (events, errors) = feed_frames(&frame);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");

    let start_count = events
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .filter(|event| matches!(event, ProviderEvent::ToolUseStarted { .. }))
        .count();
    assert_eq!(start_count, 2, "both calls must start");

    let completed = events
        .into_iter()
        .filter_map(|item| item.ok())
        .find_map(|event| match event {
            ProviderEvent::Completed(response) => Some(response),
            _ => None,
        })
        .expect("completed event");

    let uses = completed.tool_uses();
    assert_eq!(uses.len(), 2, "parallel calls must not be dropped");
    assert_eq!(uses[0].1, "read_file");
    assert_eq!(uses[0].2, serde_json::json!({"path": "Cargo.toml"}));
    assert_eq!(uses[1].1, "read_file");
    assert_eq!(uses[1].2, serde_json::json!({"path": "README.md"}));
}

#[test]
fn opening_entry_partial_args_survive_to_completion() {
    // Live failure replay: the gateway opens a call in one chunk and
    // ships the first argument fragment *inside that opening entry*.
    // Old code returned right after emitting ToolUseStarted, dropping
    // the fragment — the delta suffix alone assembled into
    // `"x.txt"}` and every run died with "malformed tool input JSON
    // (expected value at line 1 column 1)".
    let mut frame = String::from(
        r#"data: {"choices":[{"delta":{"role":"assistant","content":"He"}}]}"#,
    );
    frame.push_str("\n\n");
    frame.push_str(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
    );
    frame.push_str("\n\n");
    frame.push_str(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"x.txt\"}"}}]}}]}"#,
    );
    frame.push_str("\n\n");
    frame.push_str(
        r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
    );
    frame.push_str("\n\n");
    frame.push_str("data: [DONE]\n\n");

    let (events, errors) = feed_frames(&frame);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");

    let completed = events
        .into_iter()
        .filter_map(|item| item.ok())
        .find_map(|event| match event {
            ProviderEvent::Completed(response) => Some(response),
            _ => None,
        })
        .expect("completed event");

    let uses = completed.tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].0, "call_a");
    assert_eq!(uses[0].1, "read_file");
    assert_eq!(uses[0].2, serde_json::json!({"path": "x.txt"}));
}

#[test]
fn parallel_opening_batches_keep_every_fragment() {
    // Live shape, harder variant: two calls open in one chunk, each
    // carrying a partial argument, and their completion fragments
    // arrive together in one later chunk. This exercises both failure
    // modes at once — fragments lost on open, and the second entry of
    // a delta batch dropped because the handler returned inside the
    // loop. Both calls must assemble into valid inputs.
    let mut frame = String::from("data: {\"choices\":[{\"delta\":{\"tool_calls\":[");
    frame.push_str(
        r#"{"index":0,"id":"call_a","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}"#,
    );
    frame.push_str(",");
    frame.push_str(
        r#"{"index":1,"id":"call_b","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}"#,
    );
    frame.push_str("]}}]}\n\n");
    frame.push_str("data: {\"choices\":[{\"delta\":{\"tool_calls\":[");
    frame.push_str(
        r#"{"index":0,"function":{"arguments":"\"Cargo.toml\"}"}}"#,
    );
    frame.push_str(",");
    frame.push_str(
        r#"{"index":1,"function":{"arguments":"\"README.md\"}"}}"#,
    );
    frame.push_str("]}}]}\n\n");
    frame.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
    frame.push_str("data: [DONE]\n\n");

    let (events, errors) = feed_frames(&frame);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");

    let completed = events
        .into_iter()
        .filter_map(|item| item.ok())
        .find_map(|event| match event {
            ProviderEvent::Completed(response) => Some(response),
            _ => None,
        })
        .expect("completed event");

    let uses = completed.tool_uses();
    assert_eq!(uses.len(), 2, "both calls must survive");
    assert_eq!(uses[0].2, serde_json::json!({"path": "Cargo.toml"}));
    assert_eq!(uses[1].2, serde_json::json!({"path": "README.md"}));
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
