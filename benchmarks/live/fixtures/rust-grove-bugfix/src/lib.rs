//! grove: prune planning and execution over a fake filesystem.

pub mod executor;
pub mod fmt;
pub mod history;
pub mod paths;
pub mod plan;
pub mod parser;

pub use executor::execute;
pub use parser::{parse, Command, PruneMode};
pub use plan::{build_plan, expand_mode_abbrev, Plan};
