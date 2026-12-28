//! Deterministic mock provider for tests and offline development.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::stream;
use serde_json::Value;

use agentos_core::message::ContentBlock;
use agentos_core::model::{
    ModelRequest, ModelResponse, ProviderEvent, RequestOrigin, StopReason, Usage,
};
use agentos_core::provider::{ModelStream, Provider, ProviderError};

/// One scripted model turn.
#[derive(Debug, Clone)]
pub enum MockTurn {
    /// Pure text response ending the run.
    Text(String),
    /// One or more tool calls requested by the model.
    ToolUses(Vec<(String, Value)>),
    /// A raw scripted event stream, replayed exactly as given. The
    /// stream ends when the scripted sequence ends, so tests can
    /// script fragmented or duplicated deltas, truncated streams
    /// (no `Completed` item), per-item provider errors, and alternate
    /// stop reasons.
    Raw(Vec<Result<ProviderEvent, ProviderError>>),
}

/// Mock provider that replays scripted turns in order.
///
/// Useful for deterministic tests of the agent loop. Request count is
/// tracked so tests can assert how many model invocations occurred.
pub struct MockProvider {
    script: Mutex<Script>,
    requests: AtomicUsize,
    origins: Mutex<Vec<RequestOrigin>>,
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
            origins: Mutex::default(),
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
            origins: Mutex::default(),
        }
    }

    /// Number of model requests served so far.
    pub fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    /// For whom each request was made, oldest first.
    pub fn origins(&self) -> Vec<RequestOrigin> {
        self.origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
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

    async fn complete_stream_for(
        &self,
        request: ModelRequest,
        origin: RequestOrigin,
    ) -> Result<ModelStream, ProviderError> {
        self.origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(origin);
        self.complete_stream(request).await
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

        let items: Vec<Result<ProviderEvent, ProviderError>> = match turn {
            MockTurn::Raw(events) => events,
            MockTurn::Text(text) => {
                let response = ModelResponse {
                    content: vec![ContentBlock::Text { text }],
                    stop_reason: StopReason::EndTurn,
                    usage: Usage {
                        input_tokens: 10,
                        output_tokens: 5,
                        ..Usage::default()
                    },
                };
                scripted_response_events(response)
            }
            MockTurn::ToolUses(uses) => {
                // IDs must be unique within a run: the executor rejects a
                // repeated tool-call id (duplicate-dispatch protection), so
                // mock ids are prefixed with the request number rather than
                // resetting per turn.
                let turn_no = self.requests.load(Ordering::SeqCst) - 1;
                let content = uses
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, input))| ContentBlock::ToolUse {
                        id: format!("call_t{turn_no}_{i}"),
                        name,
                        input,
                    })
                    .collect();
                let response = ModelResponse {
                    content,
                    stop_reason: StopReason::ToolUse,
                    usage: Usage {
                        input_tokens: 10,
                        output_tokens: 20,
                        ..Usage::default()
                    },
                };
                scripted_response_events(response)
            }
        };

        Ok(Box::pin(stream::iter(items)))
    }
}

/// Delta events for a scripted response: text split across two chunks
/// to exercise delta handling, plus the terminal `Completed`.
fn scripted_response_events(response: ModelResponse) -> Vec<Result<ProviderEvent, ProviderError>> {
    let deltas: Vec<Result<ProviderEvent, ProviderError>> = response
        .content
        .iter()
        .enumerate()
        .flat_map(|(index, block)| match block {
            ContentBlock::Text { text } => {
                // Split near the middle at a UTF-8 char boundary;
                // `split_at` would panic on a non-boundary byte.
                let mid = char_boundary_midpoint(text);
                vec![
                    Ok(ProviderEvent::TextDelta {
                        text: text[..mid].to_owned(),
                    }),
                    Ok(ProviderEvent::TextDelta {
                        text: text[mid..].to_owned(),
                    }),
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

    deltas
        .into_iter()
        .chain([Ok(ProviderEvent::Completed(Box::new(response)))])
        .collect()
}

/// Closest byte offset to byte-length/2 that is a UTF-8 char boundary.
fn char_boundary_midpoint(text: &str) -> usize {
    let mut mid = text.len() / 2;
    while !text.is_char_boundary(mid) {
        mid += 1;
    }
    mid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midpoint_is_always_a_char_boundary() {
        // Regression: `split_at(len/2)` panicked when the middle byte
        // fell inside a multi-byte char.
        let text = "日本語のテキスト".repeat(3);
        let mid = char_boundary_midpoint(&text);
        assert!(
            text.is_char_boundary(mid),
            "midpoint {mid} of len {} must be a boundary",
            text.len()
        );
        let (a, b) = text.split_at(mid);
        assert_eq!(a.chars().count() + b.chars().count(), text.chars().count());

        // The scripted Text split never panics for arbitrary scripts.
        for text in ["emoji", "🦀🦀🦀🦀", "a", "", "日本"] {
            let response = ModelResponse {
                content: vec![ContentBlock::Text {
                    text: text.to_owned(),
                }],
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            };
            let events = scripted_response_events(response);
            assert_eq!(events.len(), 3, "two text deltas + Completed for {text:?}");
        }
    }
}
