//! metricar: sample aggregation + text exposition (stdlib only).

pub mod aggregator;
pub mod config;
pub mod exporter;
pub mod legacy_pipeline;
pub mod limiter;
pub mod pipeline;
pub mod registry;

pub use aggregator::{aggregate, bucket_key};
pub use registry::{register, DEFAULT_NAMESPACE};
