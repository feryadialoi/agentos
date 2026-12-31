//! Normalized model-layer types: requests, responses, streaming events.
//!
//! These types are provider-neutral. Provider-specific details (tool-call id
//! formats, reasoning metadata) are preserved where the protocol requires
//! them; everything else is normalized so the runtime can treat providers
//! uniformly.

use crate::ids::{RunId, ToolCallId};
use crate::message::{ContentBlock, Message};

/// A tool exposed to the model.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    /// JSON Schema (draft 2020-12) describing the tool input object.
    pub input_schema: serde_json::Value,
}

/// Why a model response ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its turn.
    EndTurn,
    /// The model requested tool execution.
    ToolUse,
    /// The model hit its output token limit.
    MaxTokens,
    /// Any other provider-specific stop condition.
    Other,
}

/// Approximate token usage of a model exchange.
///
/// Counts come from provider reports when available. They are *not* exact
/// billing data and are used for budgeting and context management only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Usage {
    /// Everything the model read, also what came from the provider's cache.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The part of `input_tokens` that came from the provider's cache. 0 when
    /// the provider does not say.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cached_input_tokens: u64,
}

fn is_zero(tokens: &u64) -> bool {
    *tokens == 0
}

impl Usage {
    /// Accumulates usage from another exchange.
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
    }

    /// What was used after `earlier`, of which this is a later sum.
    pub fn since(&self, earlier: &Usage) -> Usage {
        Usage {
            input_tokens: self.input_tokens.saturating_sub(earlier.input_tokens),
            output_tokens: self.output_tokens.saturating_sub(earlier.output_tokens),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_sub(earlier.cached_input_tokens),
        }
    }

    /// Total tokens reported for this usage record.
    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// A request for a single model completion.
#[derive(Debug, Clone)]
pub struct ModelRequest {
    /// Provider-specific model identifier (e.g. `claude-sonnet-4-5`).
    pub model: String,
    /// System prompt, if any.
    pub system: Option<String>,
    /// Conversation so far, in order.
    pub messages: Vec<Message>,
    /// Tools available to the model.
    pub tools: Vec<ToolDefinition>,
    /// Upper bound on generated tokens.
    pub max_output_tokens: u32,
    /// Sampling temperature, if configured.
    pub temperature: Option<f32>,
    /// How hard the model thinks; `None` leaves it to the model.
    pub effort: Option<Effort>,
}

/// How much a model thinks before it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
    /// Not every provider has this one and the next.
    XHigh,
    Max,
}

impl Effort {
    /// The word that the APIs use for it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Which run a model request belongs to, and for whom. Handed to
/// [`crate::provider::Provider::complete_stream_for`]. The default is a
/// request of unknown origin, which is never treated as the owner's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestOrigin {
    /// The run that sends the request; `None` for a request outside a run.
    pub run: Option<RunId>,
    /// Whether the request is made for the owner of this deployment.
    pub owner: bool,
}

/// A completed model response with assembled content blocks.
#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub content: Vec<ContentBlock>,
    pub stop_reason: StopReason,
    pub usage: Usage,
}

impl ModelResponse {
    /// Concatenated text of all text blocks.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if let Some(text) = block.as_text() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }

    /// All tool-use blocks requested by the model, in order.
    pub fn tool_uses(&self) -> Vec<(ToolCallId, String, serde_json::Value)> {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, input } => {
                    Some((id.clone(), name.clone(), input.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

/// An incremental event from a streaming model response.
///
/// The terminal [`ProviderEvent::Completed`] event carries the fully
/// assembled response; delta events exist purely for live observation and
/// are not required to reconstruct the response.
#[derive(Debug, Clone)]
pub enum ProviderEvent {
    /// A fragment of assistant text.
    TextDelta { text: String },
    /// A fragment of what the model thinks, or of its summary. Not part of
    /// the response.
    ThinkingDelta { text: String },
    /// The model started emitting a tool-use block.
    ToolUseStarted {
        index: usize,
        id: ToolCallId,
        name: String,
    },
    /// A fragment of a tool-use input JSON document.
    ToolUseInputDelta { index: usize, delta: String },
    /// This response comes from a fallback model, not the configured
    /// primary. Sent once, before any content of the response.
    FallbackModel {
        /// The configured primary, as `provider/model`.
        primary: String,
        /// The model that answers, as `provider/model`.
        model: String,
        /// Class of the primary's last failure (see `ProviderError::class`).
        error_class: String,
    },
    /// The response is complete; the stream ends after this event.
    Completed(Box<ModelResponse>),
}
