//! LLM provider implementations for AgentOS.
//!
//! - [`AnthropicProvider`]: streaming client for the Anthropic Messages API.
//! - [`OpenAiProvider`]: OpenAI Chat Completions dialect (also usable for
//!   Ollama and compatible gateways via `base_url`).
//! - [`RetryingProvider`]: bounded, backoff-with-jitter retry wrapper applied
//!   at stream establishment.
//! - [`MockProvider`]: deterministic provider for tests and offline runs.

pub mod idle;

pub mod anthropic;
pub mod mock;
pub mod openai;
pub mod retry;
mod sse;
pub mod tool_input;

pub use anthropic::{AnthropicConfig, AnthropicProvider, Secret};
pub use mock::{MockProvider, MockTurn};
pub use openai::{OpenAiConfig, OpenAiProvider};
pub use retry::{RetryPolicy, RetryingProvider};
