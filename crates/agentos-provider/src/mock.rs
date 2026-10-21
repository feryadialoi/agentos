//! Deterministic mock provider for tests and offline development.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::stream;
use serde_json::Value;

use agentos_core::message::ContentBlock;
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason, Usage};
use agentos_core::provider::{ModelStream, Provider, ProviderError};

/// One scripted model turn.
#[derive(Debug, Clone)]
pub enum MockTurn {
    /// Pure text response ending the run.
    Text(String),
    /// One or more tool calls requested by the model.
    ToolUses(Vec<(String, Value)>),
}

/// Mock provider that replays scripted turns in order.
///
/// Useful for deterministic tests of the agent loop. Request count is
/// tracked so tests can assert how many model invocations occurred.
pub struct MockProvider {
    script: Mutex<Script>,
    requests: AtomicUsize,
}

#[derive(Default)]
struct Script {
    queue: VecDeque<MockTurn>,
    /// When set, this turn is replayed forever after the queue empties.
    repeat: Option<MockTurn>,
}

impl MockProvider {
    /// Creates a provider replaying `turns` in order.
    pub fn new(turns: Vec<MockTurn>) -> Self {
        Self {
            script: Mutex::new(Script {
                queue: turns.into(),
                repeat: None,
            }),
            requests: AtomicUsize::new(0),
        }
    }

    /// Creates a provider that always requests the same tool calls,
    /// simulating an agent stuck in a tool loop (for turn-limit tests).
    pub fn looping(turn: MockTurn) -> Self {
        Self {
            script: Mutex::new(Script {
                queue: VecDeque::from([turn.clone()]),
                repeat: Some(turn),
            }),
            requests: AtomicUsize::new(0),
        }
    }

    /// Number of model requests served so far.
    pub fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

impl Default for MockProvider {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    async fn complete_stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let turn = {
            let mut script = self
                .script
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            script.queue.pop_front().or_else(|| script.repeat.clone())
        };
        let turn = turn.ok_or_else(|| {
            ProviderError::Protocol("mock provider has no scripted turns left".into())
        })?;

        let response = match turn {
            MockTurn::Text(text) => ModelResponse {
                content: vec![ContentBlock::Text { text }],
                stop_reason: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                },
            },
            MockTurn::ToolUses(uses) => {
                let content = uses
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, input))| ContentBlock::ToolUse {
                        id: format!("call_{i}"),
                        name,
                        input,
                    })
                    .collect();
                ModelResponse {
                    content,
                    stop_reason: StopReason::ToolUse,
                    usage: Usage {
                        input_tokens: 10,
                        output_tokens: 20,
                    },
                }
            }
        };

        let deltas: Vec<Result<ProviderEvent, ProviderError>> = response
            .content
            .iter()
            .enumerate()
            .flat_map(|(index, block)| match block {
                ContentBlock::Text { text } => {
                    // Split text across two chunks to exercise delta handling.
                    let (a, b) = text.split_at(text.len().min(text.len() / 2));
                    vec![
                        Ok(ProviderEvent::TextDelta { text: a.to_owned() }),
                        Ok(ProviderEvent::TextDelta { text: b.to_owned() }),
                    ]
                }
                ContentBlock::ToolUse { id, name, input } => vec![
                    Ok(ProviderEvent::ToolUseStarted {
                        index,
                        id: id.clone(),
                        name: name.clone(),
                    }),
                    Ok(ProviderEvent::ToolUseInputDelta {
                        index,
                        delta: input.to_string(),
                    }),
                ],
                _ => Vec::new(),
            })
            .collect();

        let items: Vec<Result<ProviderEvent, ProviderError>> = deltas
            .into_iter()
            .chain([Ok(ProviderEvent::Completed(Box::new(response)))])
            .collect();

        Ok(Box::pin(stream::iter(items)))
    }
}
