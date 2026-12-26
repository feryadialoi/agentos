//! LLM provider implementations for AgentOS.
//!
//! - [`AnthropicProvider`]: streaming client for the Anthropic Messages API.
//! - [`OpenAiProvider`]: OpenAI Chat Completions dialect (also usable for
//!   Ollama and compatible gateways via `base_url`).
//! - [`ClaudeCodeProvider`]: the owner's Claude subscription, through the
//!   signed-in `claude` program.
//! - [`RetryingProvider`]: bounded, backoff-with-jitter retry wrapper applied
//!   at stream establishment.
//! - [`FallbackProvider`]: ordered model fallback with a cool-down for a
//!   model that failed.
//! - [`MockProvider`]: deterministic provider for tests and offline runs.

pub mod idle;

pub mod anthropic;
pub mod claude_code;
pub mod fallback;
pub mod mcp_bridge;
pub mod mock;
pub mod openai;
pub mod retry;
/// Test-visible SSE decoder: the property tests must be able to drive the
/// real transport-side decoder without HTTP. Not part of the public API
/// surface; do not depend on it.
#[doc(hidden)]
pub mod sse;
pub mod tool_input;

pub use anthropic::{AnthropicConfig, AnthropicProvider, Secret};
pub use claude_code::{ClaudeCodeConfig, ClaudeCodeProvider};
pub use fallback::{FallbackProvider, FallbackStatus, FallbackTarget};
pub use mock::{MockProvider, MockTurn};
pub use openai::{OpenAiConfig, OpenAiProvider};
pub use retry::{RetryPolicy, RetryingProvider};
