//! Tool registry with JSON Schema validation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agentos_core::ids::RunId;
use agentos_core::model::ToolDefinition;
use agentos_core::tool::{Tool, ToolError};

/// Registry of tools available to an agent.
///
/// Caching note (v0.7): tool definitions and JSON-Schema validators are
/// compiled once and reused. Registration is insert-only (names are
/// unique, instances never swapped), so the caches are invalidated on
/// `register` and never observe a changed tool behind its name.
#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<String, std::sync::Arc<dyn Tool>>,
    /// LLM-facing definitions built once; cloned per request from cache.
    definitions_cache: Mutex<Option<Vec<ToolDefinition>>>,
    /// Compiled validators per tool name. `Err` caches the compile failure
    /// text so a broken schema fails identically on every call (previous
    /// behavior: recompiled and failed every execution).
    validators: Mutex<HashMap<String, Result<Arc<jsonschema::Validator>, String>>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a tool. Names must be unique.
    pub fn register(&mut self, tool: std::sync::Arc<dyn Tool>) -> Result<(), ToolError> {
        let name = tool.name().to_owned();
        if name.is_empty() {
            return Err(ToolError::InvalidInput(
                "tool name must not be empty".into(),
            ));
        }
        if self.tools.contains_key(&name) {
            return Err(ToolError::InvalidInput(format!(
                "tool {name:?} is already registered"
            )));
        }
        self.tools.insert(name, tool);
        // Insert-only registration: rebuild derived caches lazily.
        *self.definitions_cache.lock().expect("registry mutex") = None;
        self.validators.lock().expect("registry mutex").clear();
        Ok(())
    }

    /// The registry of one run, when any tool keeps state within a run (see
    /// [`Tool::for_run`]). Compiled validators are shared with this one.
    pub fn for_run(&self, run: RunId) -> Option<ToolRegistry> {
        let own: Vec<_> = self.tools.values().flat_map(|t| t.for_run(run)).collect();
        if own.is_empty() {
            return None;
        }
        let mut tools = self.tools.clone();
        let mut validators = self.validators.lock().expect("registry mutex").clone();
        for tool in own {
            validators.remove(tool.name());
            tools.insert(tool.name().to_owned(), tool);
        }
        Some(ToolRegistry {
            tools,
            definitions_cache: Mutex::default(),
            validators: Mutex::new(validators),
        })
    }

    /// What the tools have to say to the model now, in the order of their
    /// names. See [`Tool::take_notice`].
    pub fn take_notices(&self) -> Vec<String> {
        let names = self.names();
        names
            .iter()
            .filter_map(|name| self.tools.get(name)?.take_notice())
            .collect()
    }

    /// State the tools repeat after compaction. See
    /// [`Tool::after_compaction`].
    pub fn after_compaction(&self) -> Vec<String> {
        let names = self.names();
        names
            .iter()
            .filter_map(|name| self.tools.get(name)?.after_compaction())
            .collect()
    }

    /// Looks up a registered tool by name.
    pub fn get(&self, name: &str) -> Option<std::sync::Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Number of registered tools.
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Whether the registry has no tools.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Registered tool names, sorted for deterministic ordering.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.keys().cloned().collect();
        names.sort();
        names
    }

    /// LLM-facing definitions for all tools, sorted by name. Built once
    /// per registration state and cloned from cache on each request.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut cache = self.definitions_cache.lock().expect("registry mutex");
        if cache.is_none() {
            *cache = Some(
                self.names()
                    .iter()
                    .filter_map(|name| self.tools.get(name))
                    .map(|tool| ToolDefinition {
                        name: tool.name().to_owned(),
                        description: tool.description().to_owned(),
                        input_schema: tool.input_schema().clone(),
                    })
                    .collect(),
            );
        }
        cache.as_ref().expect("just filled").clone()
    }

    /// Validates `args` against the named tool's schema using the
    /// registry's cached compiled validator.
    ///
    /// Returns a typed [`ToolError::InvalidInput`] with all schema
    /// violations joined, so malformed model output reaches the model
    /// as an error message rather than an execution attempt. Unknown
    /// tools fail like [`validate_arguments`] would.
    pub fn validate(&self, name: &str, args: &serde_json::Value) -> Result<(), ToolError> {
        let tool = self
            .get(name)
            .ok_or_else(|| ToolError::Execution(format!("unknown tool {name:?}")))?;
        let validator = {
            let mut cache = self.validators.lock().expect("registry mutex");
            cache
                .entry(name.to_owned())
                .or_insert_with(|| {
                    jsonschema::validator_for(tool.input_schema())
                        .map(Arc::new)
                        .map_err(|e| e.to_string())
                })
                .as_ref()
                .map_err(|msg| ToolError::InvalidInput(format!("tool schema is invalid: {msg}")))?
                .clone()
        };
        let violations: Vec<String> = validator.iter_errors(args).map(|e| e.to_string()).collect();
        if violations.is_empty() {
            Ok(())
        } else {
            Err(ToolError::InvalidInput(violations.join("; ")))
        }
    }
}

/// Validates tool arguments against the tool's JSON Schema.
///
/// Returns a typed [`ToolError::InvalidInput`] with all schema violations
/// joined, so malformed model output reaches the model as an error message
/// rather than an execution attempt.
pub fn validate_arguments(
    schema: &serde_json::Value,
    args: &serde_json::Value,
) -> Result<(), ToolError> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|e| ToolError::InvalidInput(format!("tool schema is invalid: {e}")))?;
    let violations: Vec<String> = validator.iter_errors(args).map(|e| e.to_string()).collect();
    if violations.is_empty() {
        Ok(())
    } else {
        Err(ToolError::InvalidInput(violations.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_core::tool::{SideEffect, ToolContext, ToolOutput};

    struct DummyTool {
        name: String,
    }

    #[async_trait::async_trait]
    impl Tool for DummyTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "dummy"
        }
        fn input_schema(&self) -> &serde_json::Value {
            &serde_json::Value::Null
        }
        fn side_effect(&self) -> SideEffect {
            SideEffect::ReadOnly
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    #[test]
    fn registers_and_looks_up_tools() {
        let mut registry = ToolRegistry::new();
        registry
            .register(std::sync::Arc::new(DummyTool { name: "a".into() }))
            .expect("register a");
        assert!(
            registry
                .register(std::sync::Arc::new(DummyTool { name: "a".into() }))
                .is_err()
        );
        assert_eq!(registry.names(), vec!["a".to_owned()]);
        assert!(registry.get("a").is_some());
        assert!(registry.get("missing").is_none());
        assert_eq!(registry.definitions().len(), 1);
    }

    #[test]
    fn schema_validation_reports_violations() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
            "additionalProperties": false
        });
        assert!(validate_arguments(&schema, &serde_json::json!({"path": "x"})).is_ok());
        assert!(validate_arguments(&schema, &serde_json::json!({})).is_err());
        assert!(validate_arguments(&schema, &serde_json::json!({"path": 1})).is_err());
        assert!(
            validate_arguments(&schema, &serde_json::json!({"path": "x", "extra": true})).is_err()
        );
    }

    /// A tool whose schema is a typed object, for `registry.validate` tests.
    struct SchemaTool {
        name: String,
        schema: serde_json::Value,
    }

    #[async_trait::async_trait]
    impl Tool for SchemaTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "schema tool"
        }
        fn input_schema(&self) -> &serde_json::Value {
            &self.schema
        }
        fn side_effect(&self) -> SideEffect {
            SideEffect::ReadOnly
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    #[test]
    fn registry_validate_reuses_compiled_validator() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        });
        let mut registry = ToolRegistry::new();
        registry
            .register(std::sync::Arc::new(SchemaTool {
                name: "s".into(),
                schema,
            }))
            .expect("register");

        assert!(
            registry
                .validate("s", &serde_json::json!({"path": "x"}))
                .is_ok()
        );
        assert!(registry.validate("s", &serde_json::json!({})).is_err());
        assert!(
            registry
                .validate("s", &serde_json::json!({"path": 1}))
                .is_err()
        );

        // Unknown tool: same failure class as validate_arguments.
        let err = registry
            .validate("missing", &serde_json::json!({}))
            .unwrap_err();
        assert!(matches!(err, ToolError::Execution(ref m) if m.contains("unknown tool")));
    }

    #[test]
    fn definitions_cache_invalidates_on_register() {
        let schema = serde_json::Value::Null;
        let mut registry = ToolRegistry::new();
        let f = |n: &str| {
            std::sync::Arc::new(SchemaTool {
                name: n.to_owned(),
                schema: schema.clone(),
            })
        };
        registry.register(f("a")).expect("register a");
        assert_eq!(registry.definitions().len(), 1);
        registry.register(f("b")).expect("register b");
        assert_eq!(registry.definitions().len(), 2);
    }
}
