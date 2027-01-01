//! The subscription provider against a stand-in for the `claude` program.
//!
//! The stand-in is this test binary, started again through a small script
//! that runs only [`stand_in`]. It speaks the protocol recorded from Claude
//! Code 2.1.358 on 2026-12-26, so no login and no network are needed.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use serde_json::{Value, json};

use agentos_core::ids::RunId;
use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::{
    ModelRequest, ModelResponse, ProviderEvent, RequestOrigin, StopReason, ToolDefinition,
};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_provider::fallback::{FallbackProvider, FallbackTarget};
use agentos_provider::{ClaudeCodeConfig, ClaudeCodeProvider, MockProvider, MockTurn};

// ---------------------------------------------------------------- stand-in

/// Not a test of its own: the program the provider starts in the tests.
#[test]
#[ignore = "started by the other tests"]
fn stand_in() {
    let Ok(scenario) = std::env::var("STAND_IN_SCENARIO") else {
        return;
    };
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(play(&scenario));
    std::process::exit(0);
}

fn say(value: Value) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    writeln!(out, "{value}").unwrap();
    out.flush().unwrap();
}

fn note(value: Value) {
    use std::io::Write as _;
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(std::env::var("STAND_IN_LOG").unwrap())
        .unwrap();
    writeln!(log, "{value}").unwrap();
}

fn event(event: Value) {
    say(json!({ "type": "stream_event", "event": event, "parent_tool_use_id": null }));
}

fn message_start() {
    event(json!({ "type": "message_start", "message": { "usage": {
        "input_tokens": 2, "cache_creation_input_tokens": 1000, "cache_read_input_tokens": 200,
        "output_tokens": 1 } } }));
}

fn message_end(stop_reason: &str) {
    event(
        json!({ "type": "message_delta", "delta": { "stop_reason": stop_reason },
        "usage": { "output_tokens": 30 } }),
    );
    event(json!({ "type": "message_stop" }));
}

fn text_answer(parts: &[&str]) {
    message_start();
    event(json!({ "type": "content_block_start", "index": 0,
        "content_block": { "type": "thinking", "thinking": "" } }));
    event(json!({ "type": "content_block_delta", "index": 0,
        "delta": { "type": "signature_delta", "signature": "s" } }));
    event(json!({ "type": "content_block_start", "index": 1,
        "content_block": { "type": "text", "text": "" } }));
    for part in parts {
        event(json!({ "type": "content_block_delta", "index": 1,
            "delta": { "type": "text_delta", "text": part } }));
    }
    message_end("end_turn");
}

fn tool_calls(calls: &[(&str, &str, Value)]) {
    message_start();
    for (index, (id, name, input)) in calls.iter().enumerate() {
        event(
            json!({ "type": "content_block_start", "index": index, "content_block":
            { "type": "tool_use", "id": id, "name": format!("mcp__agentos__{name}"), "input": {} } }),
        );
        event(json!({ "type": "content_block_delta", "index": index,
            "delta": { "type": "input_json_delta", "partial_json": input.to_string() } }));
    }
    message_end("tool_use");
}

fn refuse(kind: &str, status: Value, text: &str) {
    say(
        json!({ "type": "assistant", "error": kind, "api_error_status": status,
        "message": { "model": "<synthetic>", "content": [{ "type": "text", "text": text }] } }),
    );
    say(json!({ "type": "result", "is_error": true, "api_error_status": status, "result": text }));
}

async fn play(scenario: &str) {
    let args: Vec<String> = std::env::var("STAND_IN_ARGS")
        .unwrap()
        .split('\u{1f}')
        .map(ToOwned::to_owned)
        .collect();
    let after = |flag: &str| {
        let at = args.iter().position(|arg| arg == flag)?;
        args.get(at + 1).cloned()
    };
    let read = |path: String| std::fs::read_to_string(path).unwrap();
    let mcp = after("--mcp-config").map(|path| serde_json::from_str::<Value>(&read(path)).unwrap());
    // Repeats what it reads, as `--replay-user-messages` asks for.
    let hear = || {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        let mut input: Value = serde_json::from_str(&line).unwrap();
        input["isReplay"] = true.into();
        say(input.clone());
        input
    };
    let input = hear();
    let env: Vec<String> = std::env::vars().map(|(name, _)| name).collect();
    note(
        json!({ "pid": std::process::id(), "args": args, "env": env, "mcp": mcp,
        "idle_limit": std::env::var("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT").ok(),
        "system": after("--system-prompt-file").map(read),
        "content": input["message"]["content"] }),
    );

    let rpc = |method: &'static str, params: Value| {
        let server = mcp.as_ref().unwrap()["mcpServers"]["agentos"].clone();
        async move {
            reqwest::Client::new()
                .post(server["url"].as_str().unwrap())
                .header(
                    "Authorization",
                    server["headers"]["Authorization"].as_str().unwrap(),
                )
                .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let call = |id: &str, name: &str, input: Value| {
        rpc(
            "tools/call",
            json!({ "name": name, "arguments": input,
                "_meta": { "claudecode/toolUseId": id } }),
        )
    };
    match scenario {
        "text" => text_answer(&["Hel", "lo"]),
        // As 2.1.358 does: the limits come after the end of the answer.
        "plan" => {
            text_answer(&["Hello"]);
            say(json!({ "type": "rate_limit_event", "rate_limit_info": {
                "status": "allowed", "resetsAt": 1_798_700_400, "rateLimitType": "five_hour",
                "unifiedWindows": {
                    "five_hour": { "utilization": 0.03, "resetsAt": 1_798_700_400 },
                    "seven_day": { "utilization": 0.43, "resetsAt": 1_799_002_800 },
                } } }));
            say(json!({ "type": "result", "is_error": false, "result": "" }));
            hear();
        }
        "lingers" => {
            text_answer(&["Hello"]);
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
        "slow" => {
            message_start();
            event(json!({ "type": "content_block_start", "index": 0,
                "content_block": { "type": "text", "text": "" } }));
            event(json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "text_delta", "text": "first" } }));
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        // Answers each message with how many it has had.
        "chat" => {
            for count in 1..=u32::MAX {
                text_answer(&[&format!("answer {count}")]);
                say(json!({ "type": "result", "is_error": false, "result": "" }));
                let heard = hear();
                note(json!({ "heard": heard["message"]["content"] }));
            }
        }
        "tools" | "steered" => {
            note(json!({ "listed": rpc("tools/list", json!({})).await["result"]["tools"] }));
            tool_calls(&[
                ("toolu_1", "read_file", json!({ "path": "a" })),
                ("toolu_2", "read_file", json!({ "path": "b" })),
            ]);
            let (one, two) = tokio::join!(
                call("toolu_1", "read_file", json!({ "path": "a" })),
                call("toolu_2", "read_file", json!({ "path": "b" })),
            );
            note(json!({ "results": [one["result"], two["result"]] }));
            if scenario == "steered" {
                note(json!({ "heard": hear()["message"]["content"] }));
            }
            text_answer(&["both read"]);
        }
        "crash" => {
            message_start();
            eprintln!("out of memory");
            std::process::exit(3);
        }
        "limit" => {
            let in_an_hour = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3590;
            say(json!({ "type": "rate_limit_event", "rate_limit_info":
                { "status": "rejected", "resetsAt": in_an_hour, "rateLimitType": "five_hour" } }));
            refuse("rate_limit", json!(429), "You've hit your limit");
        }
        "signed_out" => refuse(
            "authentication_failed",
            Value::Null,
            "Not logged in · Please run /login",
        ),
        "hang" => {
            // A process of its own that would outlive it.
            let helper = std::process::Command::new("sleep").arg("300").spawn();
            note(json!({ "helper": helper.unwrap().id() }));
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
        other => panic!("unknown scenario {other}"),
    }
    say(json!({ "type": "result", "is_error": false, "result": "" }));
}

struct StandIn {
    dir: tempfile::TempDir,
}

impl StandIn {
    fn new(scenario: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude");
        let script = format!(
            "#!/bin/sh\nSTAND_IN_ARGS=$(printf '%s\\037' \"$@\")\n\
             export STAND_IN_ARGS STAND_IN_SCENARIO={scenario} STAND_IN_LOG='{}'\n\
             exec '{}' stand_in --exact --ignored --nocapture\n",
            dir.path().join("log").display(),
            std::env::current_exe().unwrap().display(),
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn program(&self) -> PathBuf {
        self.dir.path().join("claude")
    }

    fn provider(&self) -> ClaudeCodeProvider {
        provider(&self.program())
    }

    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("log"))
            .unwrap_or_default()
            .split_inclusive('\n')
            // The last one may still be half written.
            .filter(|line| line.ends_with('\n'))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// What each started program was given.
    fn starts(&self) -> Vec<Value> {
        let log = self.log().into_iter();
        log.filter(|entry| entry.get("pid").is_some()).collect()
    }

    async fn logged(&self, field: &str) -> Value {
        for _ in 0..200 {
            if let Some(entry) = self.log().iter().find_map(|entry| entry.get(field)) {
                return entry.clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the stand-in never logged {field}: {:?}", self.log());
    }
}

fn provider(program: &Path) -> ClaudeCodeProvider {
    ClaudeCodeProvider::new(ClaudeCodeConfig {
        command: program.display().to_string(),
        ..ClaudeCodeConfig::default()
    })
}

// ----------------------------------------------------------------- helpers

fn read_file() -> ToolDefinition {
    ToolDefinition {
        name: "read_file".into(),
        description: "Reads a file".into(),
        input_schema: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
    }
}

fn request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "opus".into(),
        system: Some("You are Orbi.".into()),
        messages,
        tools: vec![read_file()],
        max_output_tokens: 1024,
        temperature: None,
        effort: Some(agentos_core::model::Effort::High),
    }
}

fn owner() -> RequestOrigin {
    RequestOrigin {
        run: Some(RunId::new()),
        owner: true,
    }
}

async fn drain(
    mut stream: ModelStream,
) -> (Vec<ProviderEvent>, Result<ModelResponse, ProviderError>) {
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(ProviderEvent::Completed(response)) => return (events, Ok(*response)),
            Ok(event) => events.push(event),
            Err(error) => return (events, Err(error)),
        }
    }
    panic!("the stream ended without a terminal item")
}

async fn ask(
    provider: &dyn Provider,
    request: &ModelRequest,
    origin: RequestOrigin,
) -> Result<ModelResponse, ProviderError> {
    let stream = provider
        .complete_stream_for(request.clone(), origin)
        .await?;
    drain(stream).await.1
}

fn result(id: &str, content: &str, is_error: bool) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.into(),
        content: content.into(),
        is_error,
    }
}

fn alive(pid: u64) -> bool {
    let pid = pid as i32;
    // SAFETY: neither call touches memory. The first clears an ended child of
    // this test, which would otherwise still count; the second only checks
    // that the process exists.
    unsafe {
        libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
        libc::kill(pid, 0) == 0
    }
}

async fn assert_gone_within_5s(pids: &[u64]) {
    let started = Instant::now();
    while pids.iter().any(|pid| alive(*pid)) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "still running after 5 s: {pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ------------------------------------------------------------------- tests

// spec: claude-subscription.R-017, claude-subscription.R-018
#[tokio::test]
async fn an_answer_streams_and_counts_cached_input() {
    let stand_in = StandIn::new("text");
    let provider = stand_in.provider();
    let stream = provider
        .complete_stream_for(request(vec![Message::user_text("hi")]), owner())
        .await
        .unwrap();
    let (events, response) = drain(stream).await;
    let deltas: Vec<_> = events
        .iter()
        .map(|event| match event {
            ProviderEvent::TextDelta { text } => text.as_str(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(deltas, ["Hel", "lo"]);
    let response = response.unwrap();
    assert_eq!(
        response.content,
        [ContentBlock::Text {
            text: "Hello".into()
        }]
    );
    assert_eq!(response.stop_reason, StopReason::EndTurn);
    assert_eq!(response.usage.input_tokens, 1202);
    // What it wrote to the cache was read for the first time.
    assert_eq!(response.usage.cached_input_tokens, 200);
    assert_eq!(response.usage.output_tokens, 30);
}

// spec: claude-subscription.R-017
#[tokio::test]
async fn text_arrives_before_the_answer_is_complete() {
    let stand_in = StandIn::new("slow");
    let provider = stand_in.provider();
    let mut stream = provider
        .complete_stream_for(request(vec![Message::user_text("hi")]), owner())
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(20), stream.next()).await;
    match first.expect("in time") {
        Some(Ok(ProviderEvent::TextDelta { text })) => assert_eq!(text, "first"),
        other => panic!("unexpected {other:?}"),
    }
}

// spec: claude-subscription.R-003, claude-subscription.R-005, claude-subscription.R-009
#[tokio::test]
async fn the_program_starts_with_nothing_of_its_own() {
    let stand_in = StandIn::new("text");
    let provider = stand_in.provider();
    ask(&provider, &request(vec![Message::user_text("hi")]), owner())
        .await
        .unwrap();
    let start = &stand_in.starts()[0];
    let args: Vec<&str> = start["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    let pair = |flag: &str, value: &str| args.windows(2).any(|pair| pair == [flag, value]);
    assert!(pair("--model", "opus"));
    assert!(pair("--effort", "high"));
    assert!(pair("--tools", ""), "no built-in tools: {args:?}");
    assert!(pair("--setting-sources", ""), "no user settings: {args:?}");
    for flag in [
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--no-session-persistence",
    ] {
        assert!(args.contains(&flag), "{flag}: {args:?}");
    }
    assert_eq!(start["system"], "You are Orbi.");
    let servers = start["mcp"]["mcpServers"].as_object().unwrap();
    assert_eq!(servers.keys().collect::<Vec<_>>(), ["agentos"]);
    // The token is a secret of the run: not on the command line.
    let token = servers["agentos"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .trim_start_matches("Bearer ");
    assert!(!args.iter().any(|arg| arg.contains(token)));
    // Waiting for an approval card has no limit on the program's side.
    assert_eq!(start["idle_limit"], "0");
    assert!(servers["agentos"]["timeout"].as_u64().unwrap() > 24 * 3600 * 1000);
    let env = start["env"].as_array().unwrap();
    assert!(!env.iter().any(|name| name == "ANTHROPIC_API_KEY"));
    assert!(!env.iter().any(|name| name == "CARGO_PKG_NAME"));
}

// spec: claude-subscription.R-006, claude-subscription.R-007, claude-subscription.R-008
// spec: claude-subscription.R-011, claude-subscription.R-012, claude-subscription.R-013
#[tokio::test]
async fn tool_calls_run_in_agentos_and_the_same_program_goes_on() {
    let stand_in = StandIn::new("steered");
    let provider = stand_in.provider();
    let origin = owner();
    let mut messages = vec![Message::user_text("read both")];
    let stream = provider
        .complete_stream_for(request(messages.clone()), origin)
        .await
        .unwrap();
    let (events, response) = drain(stream).await;
    let response = response.unwrap();
    let started: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::ToolUseStarted { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(started, ["read_file", "read_file"], "AgentOS's own names");
    assert_eq!(response.stop_reason, StopReason::ToolUse);
    assert_eq!(
        response.tool_uses(),
        [
            (
                "toolu_1".to_owned(),
                "read_file".to_owned(),
                json!({ "path": "a" })
            ),
            (
                "toolu_2".to_owned(),
                "read_file".to_owned(),
                json!({ "path": "b" })
            ),
        ]
    );

    let long = "x".repeat(200_000);
    messages.push(Message::assistant(response.content));
    let mut results = vec![
        result("toolu_1", &long, false),
        result("toolu_2", "denied by user", true),
    ];
    for text in [
        "a note of AgentOS",
        "<message-while-working>\nhurry\n</message-while-working>",
    ] {
        results.push(ContentBlock::Text { text: text.into() });
    }
    results.push(ContentBlock::Image {
        media_type: "image/png".into(),
        data: vec![1, 2, 3],
    });
    messages.push(Message::tool_results(results));
    let answer = ask(&provider, &request(messages), origin).await.unwrap();
    assert_eq!(answer.text(), "both read");
    assert_eq!(stand_in.starts().len(), 1, "one program for the run");

    let listed = stand_in.logged("listed").await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["name"], "read_file");
    assert!(
        listed[0]["_meta"]["anthropic/maxResultSizeChars"]
            .as_u64()
            .unwrap()
            >= 200_000
    );
    let results = stand_in.logged("results").await;
    assert_eq!(results[0]["content"][0]["text"], long);
    assert_eq!(results[0]["isError"], false);
    assert_eq!(results[1]["isError"], true);
    let second = results[1]["content"][0]["text"].as_str().unwrap();
    assert_eq!(second, "denied by user\n\na note of AgentOS");
    // The person's words come as theirs, not as the result of a tool.
    let heard = stand_in.logged("heard").await;
    let source = json!({ "type": "base64", "media_type": "image/png", "data": "AQID" });
    assert_eq!(
        heard,
        json!([{ "type": "text", "text": "hurry" }, { "type": "image", "source": source }])
    );
}

// spec: claude-subscription.R-031, claude-subscription.R-016
#[tokio::test]
async fn the_next_message_goes_to_the_program_that_knows_the_conversation() {
    let stand_in = StandIn::new("chat");
    let provider = stand_in.provider();
    // What was looked up for a message stands in front of it, and is not in
    // the stored conversation.
    let first = request(vec![Message::user_text("a memory\n\nhello")]);
    let answer = ask(&provider, &first, owner()).await.unwrap();
    assert_eq!(answer.text(), "answer 1");
    let mut messages = vec![
        Message::user_text("hello"),
        Message::assistant(answer.content),
        Message::user_text("and now?"),
    ];
    let answer = ask(&provider, &request(messages.clone()), owner()).await;
    let answer = answer.unwrap();
    assert_eq!(answer.text(), "answer 2");
    assert_eq!(stand_in.starts().len(), 1, "one program for both");
    let heard = stand_in.logged("heard").await;
    assert_eq!(heard, json!([{ "type": "text", "text": "and now?" }]));

    // Another conversation, or another system prompt, is not its own.
    let other = request(vec![
        Message::user_text("hi"),
        Message::assistant(answer.content.clone()),
        Message::user_text("and now?"),
    ]);
    ask(&provider, &other, owner()).await.unwrap();
    assert_eq!(stand_in.starts().len(), 2);
    messages.push(Message::assistant(answer.content));
    messages.push(Message::user_text("still there?"));
    let mut changed = request(messages);
    changed.system = Some("Another role.".into());
    ask(&provider, &changed, owner()).await.unwrap();
    assert_eq!(stand_in.starts().len(), 3);

    // Two are kept at most, and none outlives the provider.
    let pid = |at: usize| stand_in.starts()[at]["pid"].as_u64().unwrap();
    assert_gone_within_5s(&[pid(0)]).await;
    assert!(alive(pid(1)) && alive(pid(2)));
    drop(provider);
    assert_gone_within_5s(&[pid(1), pid(2)]).await;
}

// spec: claude-subscription.R-032
#[tokio::test]
async fn a_long_next_message_arrives_and_not_through_a_named_pipe() {
    let stand_in = StandIn::new("chat");
    let provider = stand_in.provider();
    let first = request(vec![Message::user_text("hello")]);
    let answer = ask(&provider, &first, owner()).await.unwrap();
    // The stand-in reads a named pipe to its end. `claude` on macOS does not,
    // so this looks for one.
    let args = stand_in.starts()[0]["args"].clone();
    let args: Vec<PathBuf> = serde_json::from_value(args).unwrap();
    let config = args.iter().find(|arg| arg.ends_with("mcp.json")).unwrap();
    for file in std::fs::read_dir(config.parent().unwrap()).unwrap() {
        let kind = file.unwrap().file_type().unwrap();
        assert!(!std::os::unix::fs::FileTypeExt::is_fifo(&kind));
    }

    let long = "long ".repeat(60_000);
    let next = request(vec![
        Message::user_text("hello"),
        Message::assistant(answer.content),
        Message::user_text(&long),
    ]);
    let answer = ask(&provider, &next, owner()).await.unwrap();
    assert_eq!(answer.text(), "answer 2");
    assert_eq!(stand_in.starts().len(), 1);
    let heard = stand_in.logged("heard").await;
    assert_eq!(heard[0]["text"], long);
}

// spec: claude-subscription.R-016
#[tokio::test]
async fn a_changed_conversation_gets_a_new_program() {
    let stand_in = StandIn::new("tools");
    let provider = stand_in.provider();
    let origin = owner();
    let first = request(vec![Message::user_text("read both")]);
    let response = ask(&provider, &first, origin).await.unwrap();
    let old = stand_in.starts()[0]["pid"].as_u64().unwrap();

    // Compaction put a summary in place of the first message.
    let compacted = request(vec![
        Message::user_text("[Summary of 1 earlier message]"),
        Message::assistant(response.content),
        Message::tool_results(vec![
            result("toolu_1", "A", false),
            result("toolu_2", "B", false),
        ]),
    ]);
    ask(&provider, &compacted, origin).await.unwrap();
    let starts = stand_in.starts();
    assert_eq!(starts.len(), 2);
    let told = starts[1]["content"][0]["text"].as_str().unwrap();
    for part in [
        "[Summary of 1 earlier message]",
        "Result of call toolu_1: A",
    ] {
        assert!(told.contains(part), "missing {part:?} in {told}");
    }
    assert_gone_within_5s(&[old]).await;
}

// spec: usage.R-001
#[tokio::test]
async fn the_limits_that_follow_an_answer_are_reported() {
    let mut limits = agentos_core::plan_limits::watch();
    let stand_in = StandIn::new("plan");
    let provider = stand_in.provider();
    let request = request(vec![Message::user_text("hi")]);
    ask(&provider, &request, owner()).await.unwrap();

    let told = limits.wait_for(Option::is_some);
    let told = tokio::time::timeout(Duration::from_secs(10), told).await;
    let told = told.expect("the limits come").unwrap().clone().unwrap();
    let windows: Vec<_> = told
        .windows
        .iter()
        .map(|w| (w.name.as_str(), w.used, w.resets_at_ms))
        .collect();
    assert_eq!(
        windows,
        [
            ("five_hour", 0.03, Some(1_798_700_400_000)),
            ("seven_day", 0.43, Some(1_799_002_800_000)),
        ]
    );
}

// spec: claude-subscription.R-019
#[tokio::test]
async fn a_reached_plan_limit_is_not_retried_and_says_when_it_resets() {
    let stand_in = StandIn::new("limit");
    let error = ask(
        &stand_in.provider(),
        &request(vec![Message::user_text("hi")]),
        owner(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ProviderError::PlanLimit(_)), "{error:?}");
    assert!(!error.is_retryable());
    assert!(error.is_fallback_eligible());
    let text = error.to_string();
    assert!(
        text.starts_with("plan limit reached: it resets in "),
        "{text}"
    );
}

// spec: claude-subscription.R-020
#[tokio::test]
async fn a_missing_or_signed_out_program_names_the_command_that_fixes_it() {
    let hi = request(vec![Message::user_text("hi")]);
    let stand_in = StandIn::new("signed_out");
    let signed_out = ask(&stand_in.provider(), &hi, owner()).await.unwrap_err();
    let missing = ask(&provider(Path::new("/nonexistent/claude")), &hi, owner())
        .await
        .unwrap_err();
    for (error, fix) in [(signed_out, "auth login"), (missing, "install Claude Code")] {
        assert!(matches!(error, ProviderError::Auth(_)), "{error:?}");
        assert!(error.is_fallback_eligible());
        assert!(error.to_string().contains(fix), "{error}");
    }
}

// spec: claude-subscription.R-021
#[tokio::test]
async fn a_program_that_dies_is_a_retryable_error_with_its_last_words() {
    let stand_in = StandIn::new("crash");
    let error = ask(
        &stand_in.provider(),
        &request(vec![Message::user_text("hi")]),
        owner(),
    )
    .await
    .unwrap_err();
    assert!(error.is_retryable(), "{error:?}");
    assert!(error.to_string().contains("out of memory"), "{error}");
}

// spec: claude-subscription.R-022
#[tokio::test]
async fn nothing_of_a_cancelled_answer_keeps_running() {
    let stand_in = StandIn::new("hang");
    let provider = stand_in.provider();
    let stream = provider
        .complete_stream_for(request(vec![Message::user_text("hi")]), owner())
        .await
        .unwrap();
    let helper = stand_in.logged("helper").await.as_u64().unwrap();
    let program = stand_in.starts()[0]["pid"].as_u64().unwrap();
    assert!(alive(helper) && alive(program));
    drop(stream);
    assert_gone_within_5s(&[program, helper]).await;
}

// spec: claude-subscription.R-022
#[test]
fn a_command_that_exits_right_after_the_answer_leaves_nothing() {
    // `agentos run` ends its runtime as soon as it has the answer, so no
    // background task is left to clean up.
    let stand_in = StandIn::new("lingers");
    let runtime = || tokio::runtime::Runtime::new().unwrap();
    let command = runtime();
    let answer = command.block_on(ask(
        &stand_in.provider(),
        &request(vec![Message::user_text("hi")]),
        owner(),
    ));
    assert_eq!(answer.unwrap().text(), "Hello");
    drop(command);
    let program = stand_in.starts()[0]["pid"].as_u64().unwrap();
    runtime().block_on(assert_gone_within_5s(&[program]));
}

/// Not a test of its own: an AgentOS that is killed in the middle.
#[test]
#[ignore = "started by the next test"]
fn agentos_to_kill() {
    let Ok(program) = std::env::var("KILLED_WITH_PROGRAM") else {
        return;
    };
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(async {
            let provider = provider(Path::new(&program));
            let hi = request(vec![Message::user_text("hi")]);
            ask(&provider, &hi, owner()).await
        })
        .unwrap();
}

// spec: claude-subscription.R-022
#[tokio::test]
async fn killing_agentos_ends_the_program_too() {
    let stand_in = StandIn::new("hang");
    let mut agentos = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["agentos_to_kill", "--exact", "--ignored"])
        .env("KILLED_WITH_PROGRAM", stand_in.program())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let helper = stand_in.logged("helper").await.as_u64().unwrap();
    let program = stand_in.starts()[0]["pid"].as_u64().unwrap();
    // SIGKILL: AgentOS cannot do anything about it itself.
    agentos.kill().unwrap();
    agentos.wait().unwrap();
    assert_gone_within_5s(&[program, helper]).await;
}

// spec: claude-subscription.R-022
#[tokio::test]
async fn a_run_that_ends_while_a_card_waits_ends_its_program() {
    let stand_in = StandIn::new("tools");
    let provider = stand_in.provider();
    let origin = owner();
    ask(
        &provider,
        &request(vec![Message::user_text("read both")]),
        origin,
    )
    .await
    .unwrap();
    let program = stand_in.starts()[0]["pid"].as_u64().unwrap();
    assert!(alive(program), "it waits for the results");
    provider.run_finished(origin.run.unwrap());
    assert_gone_within_5s(&[program]).await;
}

fn chain(stand_in: &StandIn, fallback: &'static str) -> FallbackProvider {
    let target = |spec: &str, model: &str, provider: Box<dyn Provider>| FallbackTarget {
        spec: spec.into(),
        model: model.into(),
        provider,
    };
    FallbackProvider::new(
        vec![
            target("claude/opus", "opus", Box::new(stand_in.provider())),
            target(
                "other/model",
                "model",
                Box::new(MockProvider::new(vec![MockTurn::Text(fallback.into())])),
            ),
        ],
        Duration::from_secs(300),
    )
}

// spec: claude-subscription.R-024
#[tokio::test]
async fn other_people_get_the_fallback_and_the_owner_still_gets_claude() {
    let stand_in = StandIn::new("text");
    let chain = chain(&stand_in, "from the other model");
    let hi = request(vec![Message::user_text("hi")]);
    let stranger = RequestOrigin {
        run: Some(RunId::new()),
        owner: false,
    };
    let answer = ask(&chain, &hi, stranger).await.unwrap();
    assert_eq!(answer.text(), "from the other model");
    assert!(stand_in.starts().is_empty(), "the program never started");
    let status = chain.status();
    assert_eq!((status.answering, status.error_class), (None, None));

    let answer = ask(&chain, &hi, owner()).await.unwrap();
    assert_eq!(answer.text(), "Hello");
}

// spec: claude-subscription.R-019, claude-subscription.R-020
#[tokio::test]
async fn the_fallback_answers_when_the_subscription_cannot() {
    for scenario in ["limit", "signed_out"] {
        let stand_in = StandIn::new(scenario);
        let chain = chain(&stand_in, "from the other model");
        let hi = request(vec![Message::user_text("hi")]);
        let answer = ask(&chain, &hi, owner()).await.unwrap();
        assert_eq!(answer.text(), "from the other model", "{scenario}");
        assert_eq!(stand_in.starts().len(), 1, "{scenario}: no retries");
    }
}

// spec: claude-subscription.R-023, claude-subscription.R-025
#[tokio::test]
async fn without_a_fallback_other_people_are_told_it_is_reserved() {
    let stand_in = StandIn::new("text");
    let provider = stand_in.provider();
    let hi = request(vec![Message::user_text("hi")]);
    for origin in [
        RequestOrigin::default(),
        RequestOrigin {
            run: Some(RunId::new()),
            owner: false,
        },
    ] {
        let error = ask(&provider, &hi, origin).await.unwrap_err();
        assert!(
            error.to_string().contains("answers only the owner"),
            "{error}"
        );
    }
    assert!(stand_in.starts().is_empty());
}

// spec: claude-subscription.R-004
#[tokio::test]
async fn debug_output_and_errors_hold_no_login() {
    // The provider has no field that could hold the login: it stays in the
    // environment and is only passed on. This guards the configuration.
    let config = format!("{:?}", ClaudeCodeConfig::default());
    assert!(!config.to_lowercase().contains("token"), "{config}");
    let stand_in = StandIn::new("signed_out");
    let error = ask(
        &stand_in.provider(),
        &request(vec![Message::user_text("hi")]),
        owner(),
    )
    .await
    .unwrap_err();
    assert!(!format!("{error:?}").contains("sk-ant-"), "{error:?}");
}
