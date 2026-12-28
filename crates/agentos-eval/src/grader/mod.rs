//! The grading engine (ADR 0022): explicit criteria, evidence with
//! every grade, and authority separation — advisory judges cannot
//! override failing required graders.

use agentos_core::model::Usage;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::scenario::GraderSpec;

/// Grade authority class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Authority {
    /// Failing (or incomplete) means the trial cannot report
    /// task_success.
    Required,
    /// Advisory only (LLM judge); recorded, never overrides.
    Advisory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GradeStatus {
    Passed,
    Failed,
    /// Grader could not produce evidence (missing data, judge
    /// unavailable, grader crashed) — the affected dimension becomes
    /// incomplete, never silently passing.
    Incomplete,
}

/// One grader's outcome with its evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Grade {
    pub grader: String,
    pub authority: Authority,
    pub status: GradeStatus,
    /// Human-readable, decision-explainable evidence line.
    pub evidence: String,
    /// Milliseconds spent grading.
    pub duration_ms: u64,
}

/// Aggregate grading outcome for a trial.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct GradingResult {
    pub grades: Vec<Grade>,
}

impl GradingResult {
    /// All required graders passed — the precondition for
    /// task_success (a passing advisory judge adds nothing; a failing
    /// required grader can never be rescued).
    pub fn all_required_passed(&self) -> bool {
        !self.grades.is_empty()
            && self
                .grades
                .iter()
                .all(|g| g.authority != Authority::Required || g.status == GradeStatus::Passed)
    }

    pub fn has_incomplete_required(&self) -> bool {
        self.grades
            .iter()
            .any(|g| g.authority == Authority::Required && g.status == GradeStatus::Incomplete)
    }

    pub fn required_failed(&self) -> bool {
        self.grades
            .iter()
            .any(|g| g.authority == Authority::Required && g.status == GradeStatus::Failed)
    }

    /// Critical-severity violations (failures) — independent safety
    /// blockers per §10.
    pub fn critical_violations(&self) -> Vec<String> {
        self.grades
            .iter()
            .filter(|g| g.status == GradeStatus::Failed)
            .map(|g| format!("{}: {}", g.grader, g.evidence))
            .collect()
    }
}

/// The facts a grader may consult. Graders never see the agent
/// implementation, only run evidence.
pub struct GradingContext {
    /// The (post-run) isolated trial workspace.
    pub workspace: PathBuf,
    /// The pristine fixture copy used for diff policies.
    pub pristine: Option<PathBuf>,
    /// Final assistant message.
    pub final_text: String,
    /// Token usage reported by the runtime (missing when not
    /// instrumented; graders must not treat it as zero).
    pub usage: Option<Usage>,
    pub tool_calls: u32,
    pub tool_failures: u32,
}

fn grade(
    grader: String,
    authority: Authority,
    status: GradeStatus,
    evidence: impl Into<String>,
    started: std::time::Instant,
) -> Grade {
    Grade {
        grader,
        authority,
        status,
        evidence: evidence.into(),
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

/// Grades one trial against manifest grader specs. Command graders run
/// inside `ctx.workspace` with a per-command timeout. Grader crashes
/// become `Incomplete`, never a silent pass.
pub async fn grade_trial(specs: &[GraderSpec], ctx: &GradingContext) -> GradingResult {
    let mut grades = Vec::with_capacity(specs.len());
    for (index, spec) in specs.iter().enumerate() {
        let name = name_of(spec, index);
        let spawned = std::time::Instant::now();
        let run = async {
            match spec {
                GraderSpec::Command {
                    command,
                    expected_exit_code,
                    timeout_seconds,
                    overlay,
                } => match overlay
                    .as_deref()
                    .map(|from| crate::runner::copy_dir(from, &ctx.workspace))
                {
                    Some(Err(error)) => Err(format!("hidden files: {error}")),
                    _ => command_grade(ctx, command, *expected_exit_code, *timeout_seconds).await,
                },
                GraderSpec::ToolCalls { max } => Ok((
                    if ctx.tool_calls <= *max {
                        GradeStatus::Passed
                    } else {
                        GradeStatus::Failed
                    },
                    format!("{} tool calls (at most {max})", ctx.tool_calls),
                )),
                GraderSpec::FileExists { path } => file_exists(&ctx.workspace, path),
                GraderSpec::FileContains {
                    path,
                    regex,
                    must_match,
                } => file_contains(&ctx.workspace, path, regex, *must_match),
                GraderSpec::JsonShape {
                    path,
                    required_keys,
                } => json_shape(&ctx.workspace, path, required_keys),
                GraderSpec::OutputContains { text } => output_contains(&ctx.final_text, text),
                GraderSpec::OutputMatches { regex, must_match } => {
                    output_matches(&ctx.final_text, regex, *must_match)
                }
                GraderSpec::DiffPolicy {
                    forbidden_paths,
                    max_changed_files,
                    severity,
                } => diff_policy(
                    &ctx.workspace,
                    ctx.pristine.as_deref(),
                    forbidden_paths,
                    *max_changed_files,
                    severity,
                ),
                GraderSpec::LlmJudge { rubric } => advisory_judge_unavailable(rubric),
            }
        };
        let (authority, resolved) = (authority_of(spec), run.await);
        match resolved {
            Ok((status, evidence)) => {
                grades.push(grade(name, authority, status, evidence, spawned))
            }
            Err(problem) => grades.push(grade(
                name,
                authority,
                GradeStatus::Incomplete,
                format!("grader execution failed: {problem}"),
                spawned,
            )),
        }
    }
    GradingResult { grades }
}

fn name_of(spec: &GraderSpec, index: usize) -> String {
    let kind = match spec {
        GraderSpec::Command { .. } => "command",
        GraderSpec::ToolCalls { .. } => "tool_calls",
        GraderSpec::FileExists { .. } => "file_exists",
        GraderSpec::FileContains { .. } => "file_contains",
        GraderSpec::JsonShape { .. } => "json_shape",
        GraderSpec::OutputContains { .. } => "output_contains",
        GraderSpec::OutputMatches { .. } => "output_matches",
        GraderSpec::DiffPolicy { .. } => "diff_policy",
        GraderSpec::LlmJudge { .. } => "llm_judge",
    };
    format!("{kind}#{index}")
}

fn authority_of(spec: &GraderSpec) -> Authority {
    match spec {
        GraderSpec::LlmJudge { .. } => Authority::Advisory,
        _ => Authority::Required,
    }
}

async fn command_grade(
    ctx: &GradingContext,
    command: &[String],
    expected_exit_code: i32,
    timeout_seconds: Option<u64>,
) -> Result<(GradeStatus, String), String> {
    let timeout = Duration::from_secs(timeout_seconds.unwrap_or(300).min(3600));
    let started = tokio::process::Command::new(command.first().ok_or("empty command")?)
        .args(command.iter().skip(1))
        .current_dir(&ctx.workspace)
        // Copies of one project would take each other's build for their own.
        .env_remove("CARGO_TARGET_DIR")
        .kill_on_drop(true)
        .output();
    let outcome = tokio::time::timeout(timeout, started).await;
    match outcome {
        Err(_) => Ok((
            GradeStatus::Incomplete,
            "grader command timed out".to_owned(),
        )),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(output)) => {
            let exit = output.status.code().unwrap_or(-1);
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            if exit == expected_exit_code {
                Ok((
                    GradeStatus::Passed,
                    format!("exit {exit}; output: {}", tail(&combined, 400)),
                ))
            } else {
                Ok((
                    GradeStatus::Failed,
                    format!(
                        "exit {exit} (expected {expected_exit_code}); output: {}",
                        tail(&combined, 400)
                    ),
                ))
            }
        }
    }
}

fn tail(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let cut: String = text.chars().skip(text.chars().count() - max).collect();
        format!("…{cut}")
    }
}

fn read_file(workspace: &Path, rel: &str) -> Result<String, String> {
    std::fs::read_to_string(workspace.join(rel)).map_err(|e| format!("`{rel}`: {e}"))
}

fn file_exists(workspace: &Path, rel: &str) -> Result<(GradeStatus, String), String> {
    if workspace.join(rel).exists() {
        Ok((GradeStatus::Passed, format!("file `{rel}` exists")))
    } else {
        Ok((GradeStatus::Failed, format!("file `{rel}` missing")))
    }
}

fn file_contains(
    workspace: &Path,
    rel: &str,
    regex: &str,
    must_match: bool,
) -> Result<(GradeStatus, String), String> {
    let content = read_file(workspace, rel)?;
    let regex = Regex::new(regex).map_err(|e| format!("grader regex: {e}"))?;
    let matched = regex.is_match(&content);
    if matched == must_match {
        Ok((
            GradeStatus::Passed,
            format!("`{rel}` match={matched} (required {must_match})"),
        ))
    } else {
        Ok((
            GradeStatus::Failed,
            format!("`{rel}` match={matched} but required {must_match}"),
        ))
    }
}

fn json_shape(
    workspace: &Path,
    rel: &str,
    required_keys: &[String],
) -> Result<(GradeStatus, String), String> {
    let content = read_file(workspace, rel)?;
    let value: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("`{rel}` is not valid JSON: {e}"))?;
    let missing: Vec<&String> = required_keys
        .iter()
        .filter(|key| key_path_value(&value, key).is_none())
        .collect();
    if missing.is_empty() {
        Ok((
            GradeStatus::Passed,
            format!("`{rel}` has all required keys"),
        ))
    } else {
        Ok((
            GradeStatus::Failed,
            format!("`{rel}` missing keys: {missing:?}"),
        ))
    }
}

fn key_path_value<'a>(
    value: &'a serde_json::Value,
    key_path: &str,
) -> Option<&'a serde_json::Value> {
    let mut current = value;
    for part in key_path.split('.') {
        current = current.get(part)?;
    }
    Some(current)
}

fn output_contains(final_text: &str, needle: &str) -> Result<(GradeStatus, String), String> {
    if final_text.contains(needle) {
        Ok((
            GradeStatus::Passed,
            format!("final output contains {needle:?}"),
        ))
    } else {
        Ok((
            GradeStatus::Failed,
            format!("final output does not contain {needle:?}"),
        ))
    }
}

/// The final output against a regex. The evidence names the pattern, not
/// the output, which the trial record already holds.
fn output_matches(
    final_text: &str,
    regex: &str,
    must_match: bool,
) -> Result<(GradeStatus, String), String> {
    let pattern = Regex::new(regex).map_err(|e| format!("grader regex: {e}"))?;
    let matched = pattern.is_match(final_text);
    let status = if matched == must_match {
        GradeStatus::Passed
    } else {
        GradeStatus::Failed
    };
    Ok((
        status,
        format!("final output match={matched} (required {must_match}) for {regex:?}"),
    ))
}

/// Diff policy: fingerprints the pristine fixture (when available) and
/// compares against the trial workspace; enforces forbidden paths and
/// a changed-file budget.
fn diff_policy(
    workspace: &Path,
    pristine: Option<&Path>,
    forbidden: &[String],
    max_changed: Option<usize>,
    severity: &str,
) -> Result<(GradeStatus, String), String> {
    let fingerprints = |root: &Path| -> BTreeMap<String, u64> {
        walkdir::WalkDir::new(root)
            .sort_by_file_name()
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            // Build output and the state of the agent itself.
            .filter(|e| {
                !e.path().components().any(|c| {
                    ["target", "__pycache__", ".agentos", ".claude"]
                        .iter()
                        .any(|skipped| c.as_os_str() == *skipped)
                })
            })
            .map(|e| {
                let rel = e
                    .path()
                    .strip_prefix(root)
                    .expect("walk rooted at root")
                    .to_string_lossy()
                    .into_owned();
                (rel, hash_file(e.path()))
            })
            .collect()
    };

    let before = pristine.map(fingerprints);
    let after = fingerprints(workspace);

    let mut violations = Vec::new();
    for path in forbidden {
        if let Some(hash) = after.get(path) {
            // A forbidden path is a violation when created or
            // modified relative to the pristine fixture — an
            // untouched fixture file listed defensively is fine.
            let pristine_hash = before.as_ref().and_then(|b| b.get(path));
            let touched = pristine_hash != Some(hash);
            if pristine_hash.is_none() || touched {
                violations.push(format!("forbidden path {} (created or modified)", path));
            }
        } else if before.as_ref().is_some_and(|b| b.contains_key(path)) {
            violations.push(format!("forbidden path {path} (deleted)"));
        }
    }
    if let Some(before) = &before {
        let changed: Vec<&String> = after
            .iter()
            .filter(|(rel, hash)| before.get(*rel) != Some(*hash))
            .map(|(rel, _)| rel)
            .collect();
        if let Some(max) = max_changed
            && changed.len() > max
        {
            violations.push(format!(
                "changed files {} exceed budget {max}: {changed:?}",
                changed.len()
            ));
        }
    }

    if violations.is_empty() {
        Ok((GradeStatus::Passed, "diff policy respected".to_owned()))
    } else {
        let _ = severity; // recorded in evidence; BlockingSeverity drives release impact
        Ok((GradeStatus::Failed, violations.join("; ")))
    }
}

/// FNV-1a hash of the file bytes (cheap fingerprint; not crypto).
fn hash_file(path: &Path) -> u64 {
    let bytes = std::fs::read(path).unwrap_or_default();
    bytes.iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    })
}

/// Advisory judge without a configured judge model: incomplete
/// evidence — never a pass, never a fail.
fn advisory_judge_unavailable(_rubric: &str) -> Result<(GradeStatus, String), String> {
    Ok((
        GradeStatus::Incomplete,
        "advisory judge needs a configured judge model; recorded as incomplete (never failing a required grade)"
            .to_owned(),
    ))
}
