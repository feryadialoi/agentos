//! LLM provider implementations for AgentOS.
//!
//! - [`AnthropicProvider`]: streaming client for the Anthropic Messages API.
//! - [`RetryingProvider`]: bounded, backoff-with-jitter retry wrapper applied
//!   at stream establishment.
//! - [`MockProvider`]: deterministic provider for tests and offline runs.

pub mod anthropic;
pub mod mock;
pub mod retry;
mod sse;

pub use anthropic::{AnthropicConfig, AnthropicProvider, Secret};
pub use mock::{MockProvider, MockTurn};
pub use retry::{RetryPolicy, RetryingProvider};
