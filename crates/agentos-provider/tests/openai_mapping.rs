//! Frame-level tests of the OpenAI-compatible mapping, mirroring the
//! Anthropic accumulator tests: no live network involved.

use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::{ModelRequest, ProviderEvent, StopReason};
use agentos_core::provider::ProviderError;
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
        "data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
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
    assert_eq!(completed.usage.cached_input_tokens, 4);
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
    frame.push(',');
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
    let mut frame =
        String::from(r#"data: {"choices":[{"delta":{"role":"assistant","content":"He"}}]}"#);
    frame.push_str("\n\n");
    frame.push_str(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
    );
    frame.push_str("\n\n");
    frame.push_str(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"x.txt\"}"}}]}}]}"#,
    );
    frame.push_str("\n\n");
    frame.push_str(r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#);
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
    frame.push(',');
    frame.push_str(
        r#"{"index":1,"id":"call_b","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}"#,
    );
    frame.push_str("]}}]}\n\n");
    frame.push_str("data: {\"choices\":[{\"delta\":{\"tool_calls\":[");
    frame.push_str(r#"{"index":0,"function":{"arguments":"\"Cargo.toml\"}"}}"#);
    frame.push(',');
    frame.push_str(r#"{"index":1,"function":{"arguments":"\"README.md\"}"}}"#);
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
        effort: Some(agentos_core::model::Effort::High),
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
    assert_eq!(body["reasoning_effort"], "high");
}

#[test]
fn thinking_is_told_apart_from_the_answer() {
    let frames = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"\",\"reasoning_content\":\"\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"yes\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let (events, errors) = feed_frames(frames);
    assert!(errors.is_empty(), "{errors:?}");
    let events: Vec<&ProviderEvent> = events.iter().flatten().collect();
    assert!(matches!(events[0], ProviderEvent::ThinkingDelta { text } if text == "hm"));
    assert!(matches!(events[1], ProviderEvent::TextDelta { text } if text == "yes"));
    let Some(ProviderEvent::Completed(response)) = events.last() else {
        panic!("{events:?}");
    };
    assert_eq!(response.text(), "yes");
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

#[test]
fn content_and_tool_calls_in_one_delta_both_survive() {
    // Regression: the early return in the text branch dropped the whole
    // tool_calls array when a delta carried content at the same time.
    let frames = concat!(
        r#"data: {"choices":[{"delta":{"content":"calling the tool; ","tool_calls":[{"index":0,"id":"call_c","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
        "\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"x.txt\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    let (events, errors) = feed_frames(frames);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");

    let ordered: Vec<&ProviderEvent> = events
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .collect();
    assert!(
        matches!(ordered.first(), Some(ProviderEvent::TextDelta { .. })),
        "text delta must come first: {ordered:?}"
    );
    assert!(matches!(
        ordered.get(1),
        Some(ProviderEvent::ToolUseStarted { .. })
    ));
    assert!(matches!(
        ordered.get(2),
        Some(ProviderEvent::ToolUseInputDelta { .. })
    ));

    let completed = completed_from(events);
    assert_eq!(completed.text(), "calling the tool; ");
    let uses = completed.tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].0, "call_c");
    assert_eq!(uses[0].2, serde_json::json!({"path": "x.txt"}));
}

fn completed_from(
    events: Vec<Result<ProviderEvent, ProviderError>>,
) -> agentos_core::model::ModelResponse {
    events
        .into_iter()
        .filter_map(|item| item.ok())
        .find_map(|event| match event {
            ProviderEvent::Completed(response) => Some(*response),
            _ => None,
        })
        .expect("completed event")
}

#[test]
fn unindexed_single_opening_entries_get_their_own_slots() {
    // Regression: an opening entry without `index` defaulted to slot 0,
    // so two unindexed opening calls collapsed into one slot and
    // concatenated their arguments.
    let frames = r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"read_file","arguments":"{\"path\": \"a.txt\"}"}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"id":"call_b","function":{"name":"read_file","arguments":"{\"path\": \"b.txt\"}"}}]}}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;

    let (events, errors) = feed_frames(frames);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");

    let starts: Vec<usize> = events
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .filter_map(|event| match event {
            ProviderEvent::ToolUseStarted { index, .. } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        vec![0, 1],
        "second unindexed call owns its own slot"
    );

    let uses = completed_from(events).tool_uses();
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0].2, serde_json::json!({"path": "a.txt"}));
    assert_eq!(uses[1].2, serde_json::json!({"path": "b.txt"}));
}

#[test]
fn unindexed_argument_fragment_keeps_default_slot_zero() {
    // An unindexed entry that carries no call identity (no id, no
    // function name) is still an argument fragment for slot 0.
    let frames = r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"\"c.txt\"}"}}]}}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;

    let (events, errors) = feed_frames(frames);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let uses = completed_from(events).tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].2, serde_json::json!({"path": "c.txt"}));
}

#[test]
fn late_provider_id_replaces_fallback_call_id() {
    // Regression: an opening entry without `id` fabricated `call_0` and
    // every later entry's real id was discarded — the final ToolUse
    // shipped a fabricated id, so tool results could not be matched.
    let frames = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"callu_real","function":{"arguments":"\"x.txt\"}"}}]}}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;

    let (events, errors) = feed_frames(frames);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");

    let started = events
        .iter()
        .filter_map(|item| item.as_ref().ok())
        .find_map(|event| match event {
            ProviderEvent::ToolUseStarted { id, .. } => Some(id.clone()),
            _ => None,
        })
        .expect("tool start event");
    assert_eq!(
        started, "call_0",
        "ToolUseStarted carries the fallback id (later fixed up)"
    );

    let uses = completed_from(events).tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(
        uses[0].0, "callu_real",
        "final ToolUse carries the provider id"
    );
}

#[test]
fn escaped_quotes_spanning_fragment_boundaries_assemble() {
    // A backslash-escaped quote split across deltas — the fragment
    // boundary falls between `\` and `"`. delta1 ends with a lone
    // backslash, delta2 opens with the (escaped) quote.
    let frame1 = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_q","function":{"name":"grep","arguments":"{\"path\": \"a\\\\b.rs\", \"note\": \"say \\"}}]}}]}"#;
    let frame2 = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"hi\\\"\"}"}}]}}]}"#;
    let frames = format!("{frame1}\n\n{frame2}\n\n");
    let frames = frames
        + "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n"
        + "data: [DONE]\n\n";

    let (events, errors) = feed_frames(&frames);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let uses = completed_from(events).tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(
        uses[0].2,
        serde_json::json!({"path": "a\\b.rs", "note": "say \"hi\""}),
        "escaped quotes spanning the fragment boundary must reassemble"
    );
}

#[test]
fn duplicated_complete_args_payload_first_document_wins() {
    // A duplicated complete payload arriving as a later delta used to
    // concatenate into invalid JSON. Recovery keeps the FIRST document,
    // so the call stays executable with a known argument value.
    let frames = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_d","function":{"name":"read_file","arguments":"{\"path\": \"x.txt\"}"}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\": \"x.txt\"}"}}]}}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

 "#;

    let (events, errors) = feed_frames(frames);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    let completed = completed_from(events);
    assert_eq!(completed.stop_reason, StopReason::ToolUse);
    let uses = completed.tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].2, serde_json::json!({"path": "x.txt"}));
}

#[test]
fn truncated_args_with_finish_reason_still_completes() {
    // EOF-truncated arguments plus a finish_reason: recovery closes
    // the document, the run completes, and the tool keeps only bytes
    // the provider actually sent.
    let frames = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_t","function":{"name":"read_file","arguments":"{\"path\": \"cut.rs\", \"note\": \"par"}}]}}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;

    let (events, errors) = feed_frames(frames);
    assert!(
        errors.is_empty(),
        "recovered truncation must complete: {errors:?}"
    );
    let completed = completed_from(events);
    assert_eq!(
        completed.stop_reason,
        StopReason::MaxTokens,
        "cut arguments are reported as an output limit stop so the call is not run"
    );
    let uses = completed.tool_uses();
    assert_eq!(uses.len(), 1);
    assert_eq!(
        uses[0].2,
        serde_json::json!({"path": "cut.rs", "note": "par"}),
        "repaired input contains only provider-sent bytes"
    );
}

#[test]
fn mid_document_corrupted_args_fail_instead_of_wrong_dispatch() {
    // Reordered/shifted fragments (not a truncation): the old balance
    // repair produced plausible-but-wrong JSON that could be dispatched
    // to a tool. This must fail as a protocol error instead.
    let frames = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_m","function":{"name":"read_file","arguments":"{\"path\": \"},{\"path\""}}]}}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;

    let (events, errors) = feed_frames(frames);
    assert!(
        !events
            .iter()
            .any(|item| matches!(item, Ok(ProviderEvent::Completed(_)))),
        "corrupted args must not complete into a viable tool call"
    );
    match errors.first() {
        Some(ProviderError::Protocol(message)) => {
            assert!(
                message.starts_with("malformed tool input JSON"),
                "typed protocol error expected, got: {message}"
            );
        }
        other => panic!("expected a protocol error, got: {other:?}"),
    }
}

#[test]
fn malformed_tool_args_surface_a_typed_protocol_error() {
    // A fully valid stream whose assembled arguments are simply not
    // JSON: typed protocol error, no Completed event.
    let frames = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_j","function":{"name":"read_file","arguments":"not json at all"}}]}}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;

    let (events, errors) = feed_frames(frames);
    assert!(
        !events
            .iter()
            .any(|item| matches!(item, Ok(ProviderEvent::Completed(_))))
    );
    match errors.first() {
        Some(ProviderError::Protocol(message)) => {
            assert!(
                message.starts_with("malformed tool input JSON"),
                "{message}"
            );
        }
        other => panic!("expected a protocol error, got: {other:?}"),
    }
}
