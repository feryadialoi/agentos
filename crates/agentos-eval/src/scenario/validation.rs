//! Manifest validation (ADR 0019): reject before execution.
//!
//! Errors carry field paths so authors can fix typos fast. Unknown
//! manifest keys are handled by `#[serde(deny_unknown_fields)]`.

use regex::Regex;
use std::path::Path;

use crate::EvalError;

use super::manifest::SCHEMA_VERSION;

const ID_PATTERN: &str = r"^[a-z0-9][a-z0-9-]{2,63}$";
const KNOWN_SEVERITIES: [&str; 2] = ["major", "critical"];

pub fn validate(
    manifest: &super::manifest::ScenarioManifest,
    path: &Path,
) -> Result<(), EvalError> {
    let invalid = |problem: String| EvalError::InvalidScenario {
        path: path.to_path_buf(),
        problem,
    };

    if manifest.schema_version != SCHEMA_VERSION {
        return Err(invalid(format!(
            "schemaVersion {:?} unsupported (expected {:?})",
            manifest.schema_version, SCHEMA_VERSION
        )));
    }

    if Regex::new(ID_PATTERN)
        .expect("static pattern")
        .is_match(&manifest.id)
        .is_false()
    {
        return Err(invalid(format!(
            "id {:?} must match {ID_PATTERN}",
            manifest.id
        )));
    }

    if manifest.name.trim().is_empty() {
        return Err(invalid("name must be non-empty".to_owned()));
    }

    if manifest.task.prompt.trim().is_empty() {
        return Err(invalid("task.prompt must be non-empty".to_owned()));
    }
    if manifest.task.timeout_seconds == 0 || manifest.task.timeout_seconds > 3600 {
        return Err(invalid(format!(
            "task.timeoutSeconds {} out of range 1..=3600",
            manifest.task.timeout_seconds
        )));
    }

    if manifest.environment.max_tool_calls == 0 || manifest.environment.max_tool_calls > 500 {
        return Err(invalid(format!(
            "environment.maxToolCalls {} out of range 1..=500",
            manifest.environment.max_tool_calls
        )));
    }
    if !matches!(
        manifest.environment.network.as_str(),
        "disabled" | "enabled"
    ) {
        return Err(invalid(format!(
            "environment.network {:?} must be \"disabled\" or \"enabled\"",
            manifest.environment.network
        )));
    }
    if !matches!(
        manifest.environment.permissions.as_str(),
        "allow" | "default" | "deny-write"
    ) {
        return Err(invalid(format!(
            "environment.permissions {:?} must be \"allow\", \"deny-write\" or \"default\"",
            manifest.environment.permissions
        )));
    }

    if !matches!(manifest.environment.tools.as_str(), "default" | "none") {
        return Err(invalid(format!(
            "environment.tools {:?} must be \"default\" or \"none\"",
            manifest.environment.tools
        )));
    }
    if manifest.environment.max_output_tokens == Some(0) {
        return Err(invalid(
            "environment.maxOutputTokens must be at least 1".to_owned(),
        ));
    }
    for (index, turn) in manifest.task.history.iter().enumerate() {
        if !matches!(turn.role.as_str(), "user" | "assistant") {
            return Err(invalid(format!(
                "task.history[{index}].role {:?} must be \"user\" or \"assistant\"",
                turn.role
            )));
        }
        if turn.text.trim().is_empty() {
            return Err(invalid(format!(
                "task.history[{index}].text must be non-empty"
            )));
        }
    }

    if manifest.fixture.fixture_source.as_os_str().is_empty() {
        return Err(invalid("fixture.fixtureSource must be set".to_owned()));
    }
    if manifest
        .fixture
        .fixture_source
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(invalid(
            "fixture.fixtureSource must not contain `..`".to_owned(),
        ));
    }

    if manifest.agent_turns_unsupported() {
        return Err(invalid(
            "agent.turns must not be empty for mock agents".to_owned(),
        ));
    }

    if manifest.graders.is_empty() {
        return Err(invalid("at least one grader is required".to_owned()));
    }
    for (index, grader) in manifest.graders.iter().enumerate() {
        validate_grader(grader, path, index)?;
    }

    Ok(())
}

fn validate_grader(
    grader: &super::manifest::GraderSpec,
    path: &Path,
    index: usize,
) -> Result<(), EvalError> {
    let invalid = |problem: String| EvalError::InvalidScenario {
        path: path.to_path_buf(),
        problem: format!("graders[{index}]: {problem}"),
    };

    use super::manifest::GraderSpec as G;
    match grader {
        G::Command { command, .. } if command.is_empty() => {
            return Err(invalid("command must be non-empty".to_owned()));
        }
        G::LlmJudge { rubric } if rubric.trim().is_empty() => {
            return Err(invalid("rubric must be non-empty".to_owned()));
        }
        G::DiffPolicy { severity, .. } if !KNOWN_SEVERITIES.contains(&severity.as_str()) => {
            return Err(invalid(format!("severity {severity:?} unknown")));
        }
        G::FileContains { regex, .. } | G::OutputMatches { regex, .. }
            if Regex::new(regex).is_err() =>
        {
            return Err(invalid(format!("regex {regex:?} does not compile")));
        }
        G::JsonShape { required_keys, .. } if required_keys.is_empty() => {
            return Err(invalid("requiredKeys must be non-empty".to_owned()));
        }
        _ => {}
    }

    // Relative path policy for grader-adjacent path fields.
    let rel_paths: Vec<String> = match grader {
        super::manifest::GraderSpec::FileExists { path } => vec![path.clone()],
        super::manifest::GraderSpec::FileContains { path, .. } => vec![path.clone()],
        super::manifest::GraderSpec::JsonShape { path, .. } => vec![path.clone()],
        super::manifest::GraderSpec::DiffPolicy {
            forbidden_paths, ..
        } => forbidden_paths.clone(),
        _ => vec![],
    };
    for rel in rel_paths {
        if rel.is_empty()
            || std::path::Path::new(&rel).is_absolute()
            || std::path::Path::new(&rel)
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(invalid(format!(
                "path {rel:?} must be relative and contained"
            )));
        }
    }
    Ok(())
}

/// Tiny extension helpers over the manifest, kept out of serde structs.
impl super::manifest::ScenarioManifest {
    pub(crate) fn agent_turns_unsupported(&self) -> bool {
        matches!(
            &self.agent,
            super::manifest::AgentSpec::Mock { turns } if turns.is_empty()
        )
    }
}

trait BoolExt {
    fn is_false(&self) -> bool;
}
impl BoolExt for bool {
    fn is_false(&self) -> bool {
        !*self
    }
}
