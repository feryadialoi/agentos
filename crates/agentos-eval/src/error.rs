//! Evaluation-system errors.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("scenario manifest {path:?}: {problem}")]
    InvalidScenario { path: PathBuf, problem: String },

    #[error("scenario fixture missing: {0}")]
    MissingFixture(PathBuf),

    #[error("duplicate scenario id {0:?} (from {1} and {2})")]
    DuplicateScenario(String, PathBuf, PathBuf),

    #[error("run budget exhausted: {0}")]
    BudgetExhausted(String),

    #[error("failed to read scenario registry: {0}")]
    RegistryRead(String),

    #[error("persistence failed for {path:?}: {source}")]
    Persistence {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("run {0:?} not found under storage root")]
    RunNotFound(String),

    #[error("run comparison rejected: {0}")]
    Comparison(String),

    #[error("adapter execution failed: {0}")]
    Adapter(String),

    #[error("grader {grader:?} failed to run: {problem}")]
    GraderRun { grader: String, problem: String },
}
