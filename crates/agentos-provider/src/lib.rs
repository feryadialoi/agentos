//! LLM provider implementations for AgentOS.
//!
//! - [`AnthropicProvider`]: streaming client for the Anthropic Messages API.
//! - [`OpenAiProvider`]: OpenAI Chat Completions dialect (also usable for
//!   Ollama and compatible gateways via `base_url`).
//! - [`RetryingProvider`]: bounded, backoff-with-jitter retry wrapper applied
//!   at stream establishment.
//! - [`FallbackProvider`]: ordered model fallback with a cool-down for a
//!   model that failed.
//! - [`MockProvider`]: deterministic provider for tests and offline runs.

pub mod idle;

pub mod anthropic;
pub mod fallback;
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
pub use fallback::{FallbackProvider, FallbackStatus, FallbackTarget};
pub use mock::{MockProvider, MockTurn};
pub use openai::{OpenAiConfig, OpenAiProvider};
pub use retry::{RetryPolicy, RetryingProvider};
