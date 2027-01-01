//! AgentOS execution engine.
//!
//! The [`Executor`] drives the model-tool-model loop: it assembles requests,
//! streams model responses, validates and executes tool calls under the
//! configured permission policy, and feeds results back to the model until
//! the turn completes, the turn limit is reached, or execution is cancelled.

mod aside;
pub mod compaction;
mod error;
mod executor;
pub mod extension;
mod finish_check;
mod project_rules;

pub use aside::LATE_RESULT;
pub use compaction::{
    COMPACTED, CompactError, ContextCompactor, NoCompaction, SlidingWindowCompactor,
    SummarizingCompactor, droppable_prefix, pairing_is_intact, resume_safe_tail,
};
pub use error::AgentError;
pub use executor::{
    ContextParts, ExecutionConfig, Executor, OutputView, RunResult, RunToolPolicy, STEERED_PREFIX,
    SteerQueue, Steered,
};

/// Re-export of the session abstraction for embedders of the runtime.
pub use agentos_session::{RunSummary, SessionStore};
