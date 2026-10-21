//! Tool registry with JSON Schema validation.

use std::collections::HashMap;

use agentos_core::model::ToolDefinition;
use agentos_core::tool::{Tool, ToolError};

/// Registry of tools available to an agent.
#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<String, std::sync::Arc<dyn Tool>>,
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
        Ok(())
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

    /// LLM-facing definitions for all tools, sorted by name.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.names()
            .iter()
            .filter_map(|name| self.tools.get(name))
            .map(|tool| ToolDefinition {
                name: tool.name().to_owned(),
                description: tool.description().to_owned(),
                input_schema: tool.input_schema().clone(),
            })
            .collect()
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
}
