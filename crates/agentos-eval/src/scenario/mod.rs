//! Scenario schema, registry and validation.

pub(crate) mod manifest;
pub(crate) mod registry;
pub(crate) mod validation;

pub use manifest::{
    AgentSpec, EnvironmentSpec, FixtureSpec, GraderSpec, HistoryTurnSpec, LoadedScenario,
    MockTurnSpec, ProviderInstanceSpec, SCHEMA_VERSION, ScenarioCategory, ScenarioManifest,
    TaskSpec, load_manifest,
};
pub use registry::{ScenarioRegistry, SuiteSpec};
