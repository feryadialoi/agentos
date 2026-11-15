//! Model fallback through the agent: configuration errors at build time,
//! history across a switch, and no second answer after partial output.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use tempfile::tempdir;

use agentos::prelude::*;
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason};
use agentos_core::provider::ModelStream;
use agentos_provider::retry::RetryPolicy;

/// One scripted answer to a `complete_stream` call.
#[derive(Clone)]
enum Step {
    /// Establishment fails.
    Fail(ProviderError),
    /// A complete response with these content blocks.
    Respond(Vec<ContentBlock>),
    /// A raw stream, replayed as given.
    Stream(Vec<Result<ProviderEvent, ProviderError>>),
}

/// Replays `steps` in order, then `rest` forever, and keeps every request.
struct Scripted {
    name: &'static str,
    steps: Mutex<VecDeque<Step>>,
    rest: Step,
    calls: AtomicUsize,
    requests: Mutex<Vec<ModelRequest>>,
}

impl Scripted {
    fn new(name: &'static str, steps: Vec<Step>, rest: Step) -> Arc<Self> {
        Arc::new(Self {
            name,
            steps: Mutex::new(steps.into()),
            rest,
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn text(text: &str) -> Step {
    Step::Respond(vec![ContentBlock::Text { text: text.into() }])
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        self.name
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front();
        match step.unwrap_or_else(|| self.rest.clone()) {
            Step::Fail(error) => Err(error),
            Step::Stream(items) => Ok(Box::pin(futures::stream::iter(items))),
            Step::Respond(content) => {
                let stop_reason = if content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
                {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                let mut items: Vec<Result<ProviderEvent, ProviderError>> = content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => {
                            Some(Ok(ProviderEvent::TextDelta { text: text.clone() }))
                        }
                        _ => None,
                    })
                    .collect();
                items.push(Ok(ProviderEvent::Completed(Box::new(ModelResponse {
                    content,
                    stop_reason,
                    usage: Default::default(),
                }))));
                Ok(Box::pin(futures::stream::iter(items)))
            }
        }
    }
}

fn fast_retries() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 2,
        initial_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(2),
        jitter: 0.0,
    }
}

fn build_err_text(result: Result<Agent, agentos::builder::BuildError>) -> String {
    match result {
        Ok(_) => panic!("expected the build to fail"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_fallback_entry_that_does_not_resolve_fails_the_build() {
    let dir = tempdir().unwrap();
    let builder = |fallbacks: &[&str]| {
        Agent::builder()
            .workspace(dir.path())
            .with_mock_provider(vec![])
            .model("mock/primary")
            .fallback_models(fallbacks.iter().copied())
            .build()
    };

    let unknown = build_err_text(builder(&["mock/second", "nowhere/model-x"]));
    assert!(
        unknown.contains("fallback model \"nowhere/model-x\"")
            && unknown.contains("nowhere")
            && unknown.contains("registered instances: mock"),
        "{unknown}"
    );
    let bare = build_err_text(builder(&["model-x"]));
    assert!(
        bare.contains("fallback model \"model-x\"") && bare.contains("<provider>/<model-id>"),
        "{bare}"
    );
    let no_model = build_err_text(builder(&["mock/"]));
    assert!(no_model.contains("fallback model \"mock/\""), "{no_model}");

    let agent = builder(&["mock/second"]).expect("a resolvable fallback builds");
    let status = agent.fallback_status().expect("a chain is installed");
    assert_eq!(status.primary, "mock/primary");
    assert_eq!(status.answering, None);

    let single = builder(&[]).expect("no fallbacks is the default");
    assert!(
        single.fallback_status().is_none(),
        "no chain without fallbacks"
    );
}

#[test]
fn fallback_settings_are_read_from_the_config_file() {
    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        r#"{
          "model": "openai/gpt-5",
          "fallback_models": ["anthropic/claude-sonnet-4-5", "ollama/qwen3-coder"],
          "fallback_cooldown_seconds": 120,
        }"#,
    )
    .unwrap();
    let config = agentos::Config::load(dir.path()).expect("config parses");
    assert_eq!(
        config.fallback_models.as_deref(),
        Some(
            &[
                "anthropic/claude-sonnet-4-5".to_owned(),
                "ollama/qwen3-coder".to_owned()
            ][..]
        )
    );
    assert_eq!(config.fallback_cooldown_seconds, Some(120));
}

#[tokio::test]
async fn history_with_tool_calls_survives_a_switch_to_the_fallback() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "the note").unwrap();

    // The primary answers the first turn with a tool call, then its
    // account stops working.
    let primary = Scripted::new(
        "alpha",
        vec![Step::Respond(vec![
            ContentBlock::Text {
                text: "reading".into(),
            },
            ContentBlock::ToolUse {
                id: "toolu_01primary".into(),
                name: "read_file".into(),
                input: serde_json::json!({"path": "note.txt"}),
            },
        ])],
        Step::Fail(ProviderError::Auth("402 Payment Required".into())),
    );
    let fallback = Scripted::new("beta", vec![], text("the note says: the note"));

    let agent = Agent::builder()
        .workspace(dir.path())
        .with_default_tools()
        .with_provider(primary.clone())
        .with_provider(fallback.clone())
        .model("alpha/alpha-model")
        .fallback_models(["beta/beta-model"])
        .retry_policy(fast_retries())
        .build()
        .expect("agent");

    let mut stream = agent
        .stream("what does the note say?")
        .await
        .expect("stream");
    let mut fallbacks = Vec::new();
    while let Some(event) = stream.next().await {
        if let AgentEvent::ModelFallback {
            from,
            to,
            error_class,
        } = event
        {
            fallbacks.push((from, to, error_class));
        }
    }
    let result = stream
        .result()
        .await
        .expect("the fallback finishes the run");
    assert_eq!(result.text(), "the note says: the note");
    assert_eq!(
        fallbacks,
        vec![(
            "alpha/alpha-model".to_owned(),
            "beta/beta-model".to_owned(),
            "auth".to_owned()
        )]
    );

    // The fallback saw the whole history, with the call and its result
    // still paired, under its own model id.
    let requests = fallback.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model, "beta-model");
    let blocks: Vec<&ContentBlock> = requests[0]
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .collect();
    let call = blocks.iter().position(
        |block| matches!(block, ContentBlock::ToolUse { id, .. } if id == "toolu_01primary"),
    );
    let outcome = blocks.iter().position(|block| {
        matches!(
            block,
            ContentBlock::ToolResult { tool_use_id, is_error: false, content }
                if tool_use_id == "toolu_01primary" && content.contains("the note")
        )
    });
    assert!(
        matches!((call, outcome), (Some(call), Some(outcome)) if call < outcome),
        "tool call and result reach the fallback in order: {blocks:?}"
    );
    assert_eq!(primary.calls(), 2, "one answer, then one failed request");

    let status = agent.fallback_status().expect("chain");
    assert_eq!(status.answering.as_deref(), Some("beta/beta-model"));
    assert_eq!(status.error_class.as_deref(), Some("auth"));
}

#[tokio::test]
async fn a_failure_after_partial_output_does_not_produce_a_second_answer() {
    let dir = tempdir().unwrap();
    let primary = Scripted::new(
        "alpha",
        vec![],
        Step::Stream(vec![
            Ok(ProviderEvent::TextDelta {
                text: "The answer is".into(),
            }),
            Err(ProviderError::Network("connection reset".into())),
        ]),
    );
    let fallback = Scripted::new("beta", vec![], text("a different answer"));

    let agent = Agent::builder()
        .workspace(dir.path())
        .with_provider(primary.clone())
        .with_provider(fallback.clone())
        .model("alpha/alpha-model")
        .fallback_models(["beta/beta-model"])
        .retry_policy(fast_retries())
        .midstream_retry_attempts(0)
        .build()
        .expect("agent");

    let mut stream = agent.stream("question").await.expect("stream");
    let mut chunks = Vec::new();
    while let Some(event) = stream.next().await {
        if let AgentEvent::ModelResponseChunk { text } = event {
            chunks.push(text);
        }
    }
    let failed = stream.result().await.expect_err("the run fails");
    assert!(
        matches!(failed, AgentError::Provider(ProviderError::Network(_))),
        "{failed:?}"
    );
    assert_eq!(chunks, vec!["The answer is".to_owned()]);
    assert_eq!(fallback.calls(), 0, "the fallback never answered this turn");
    assert_eq!(agent.fallback_status().expect("chain").answering, None);
}
