//! Quality gates with real evidence (§3E).
//!
//! A gate's verdict is bound to evidence captured at evaluation time:
//! shell gates record the command, exit code, and bounded output tails;
//! reviewer gates record the structured review envelope. Engine runs one
//! evaluation round: any FAIL ⇒ bounded rework or escalation — never an
//! unbounded evaluation loop.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::error::WorkflowError;
use crate::events::GateVerdict;
use crate::spec::GateKind;
use crate::store::GateResult;

/// Bounded evidence of one gate evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateEvidence {
    /// Shell command or reviewer identity.
    pub source: String,
    /// Exit code (shell gates); reviewer gates record `None`.
    pub exit_code: Option<i32>,
    /// Last 8 KiB of stdout.
    pub stdout_tail: String,
    /// Last 4 KiB of stderr.
    pub stderr_tail: String,
    pub duration_ms: u64,
}

/// Runs the *shell* gates of a team config (deterministic checks:
/// build, tests, security commands). Reviewer gates are engine-driven
/// (they need live agents); this runner is provider-free and testable
/// offline.
#[derive(Debug, Clone)]
pub struct ShellGateRunner {
    /// Working tree the commands run in (integration state).
    pub workspace: PathBuf,
    /// Overall timeout per command.
    pub default_timeout: Duration,
}

impl ShellGateRunner {
    /// Runner anchored at the parent repo root.
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            default_timeout: Duration::from_secs(600),
        }
    }

    /// Executes one shell gate; exit code 0 = PASS.
    pub async fn run(
        &self,
        name: &str,
        kind: &GateKind,
        gate_timeout: Option<u64>,
    ) -> Result<GateResult, WorkflowError> {
        let GateKind::Shell {
            command,
            cwd,
            timeout_secs,
        } = kind
        else {
            return Err(WorkflowError::GateError {
                gate: name.to_owned(),
                detail: "shell runner cannot evaluate a reviewer gate".into(),
            });
        };

        let dir = match cwd {
            Some(rel) => self.workspace.join(rel),
            None => self.workspace.clone(),
        };
        if !dir.is_dir() {
            return Err(WorkflowError::GateError {
                gate: name.to_owned(),
                detail: format!("gate cwd {} is not a directory", dir.display()),
            });
        }

        let timeout = gate_timeout
            .or(*timeout_secs)
            .map(Duration::from_secs)
            .unwrap_or(self.default_timeout);

        let started = Instant::now();
        let outcome = tokio::time::timeout(
            timeout,
            tokio::task::spawn_blocking({
                let command = command.clone();
                let dir = dir.clone();
                move || {
                    std::process::Command::new("sh")
                        .arg("-c")
                        .arg(&command)
                        .current_dir(&dir)
                        .env("GIT_AUTHOR_NAME", "agentos-gates")
                        .env("GIT_AUTHOR_EMAIL", "agentos@gates.local")
                        .env("GIT_COMMITTER_NAME", "agentos-gates")
                        .env("GIT_COMMITTER_EMAIL", "agentos@gates.local")
                        .output()
                }
            }),
        )
        .await;

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let result = match outcome {
            Err(_) => GateResult {
                gate: name.to_owned(),
                verdict: GateVerdict::Fail,
                round: 0,
                evidence: serde_json::to_value(GateEvidence {
                    source: command.clone(),
                    exit_code: None,
                    stdout_tail: String::new(),
                    stderr_tail: format!("gate timed out after {}s", timeout.as_secs()),
                    duration_ms,
                })
                .unwrap_or_else(|_| serde_json::json!({})),
                at_ms: crate::now_ms(),
            },
            Ok(Err(join_error)) => {
                return Err(WorkflowError::GateError {
                    gate: name.to_owned(),
                    detail: format!("gate task failed: {join_error}"),
                });
            }
            Ok(Ok(Err(io_error))) => {
                return Err(WorkflowError::GateError {
                    gate: name.to_owned(),
                    detail: format!("gate command failed to spawn: {io_error}"),
                });
            }
            Ok(Ok(Ok(output))) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let exit_code = output.status.code();
                GateResult {
                    gate: name.to_owned(),
                    verdict: if exit_code == Some(0) {
                        GateVerdict::Pass
                    } else {
                        GateVerdict::Fail
                    },
                    round: 0,
                    evidence: serde_json::to_value(GateEvidence {
                        source: command.clone(),
                        exit_code,
                        stdout_tail: tail(&stdout, 8192),
                        stderr_tail: tail(&stderr, 4096),
                        duration_ms,
                    })
                    .unwrap_or_else(|_| serde_json::json!({})),
                    at_ms: crate::now_ms(),
                }
            }
        };

        Ok(result)
    }
}

/// Tail-keeps the last `max` bytes (UTF-8-aware-ish; lossy loss-aware).
fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let cut = text.len() - max;
    let head = if text.is_char_boundary(cut) {
        cut
    } else {
        text.char_indices()
            .find(|(i, _)| *i >= cut)
            .map(|(i, _)| i)
            .unwrap_or(cut)
    };
    format!("…(truncated)…{}", &text[head..])
}

/// Aggregates one round of gate results.
#[derive(Debug, Clone)]
pub struct GateRoundResult {
    pub results: Vec<GateResult>,
}

impl GateRoundResult {
    /// Gate round passed iff every result passed.
    pub fn passed(&self) -> bool {
        self.results.iter().all(|r| r.verdict == GateVerdict::Pass)
    }

    /// Evidence summary for events.
    pub fn summary(&self) -> String {
        self.results
            .iter()
            .map(|r| format!("{}:{:?}", r.gate, r.verdict))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Facts for the rework loop (failing gates + their evidence).
    pub fn failing(&self) -> Vec<&GateResult> {
        self.results
            .iter()
            .filter(|r| r.verdict != GateVerdict::Pass)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::GateDef;

    #[tokio::test]
    async fn passing_command_gate() {
        let runner = ShellGateRunner::new(std::env::temp_dir());
        let result = runner
            .run(
                "trivial",
                &GateKind::Shell {
                    command: "true".into(),
                    cwd: None,
                    timeout_secs: Some(5),
                },
                None,
            )
            .await
            .expect("gate runs");
        assert_eq!(result.verdict, GateVerdict::Pass);
        assert_eq!(result.evidence["exitCode"], 0);
    }

    #[tokio::test]
    async fn failing_command_gate_captures_evidence() {
        let runner = ShellGateRunner::new(std::env::temp_dir());
        let result = runner
            .run(
                "tests",
                &GateKind::Shell {
                    command: "echo 'unit failure'; exit 3".into(),
                    cwd: None,
                    timeout_secs: Some(5),
                },
                None,
            )
            .await
            .expect("gate runs");
        assert_eq!(result.verdict, GateVerdict::Fail);
        let evidence = result.evidence;
        assert_eq!(evidence["exitCode"], 3);
        assert!(
            evidence["stdoutTail"]
                .as_str()
                .expect("tail")
                .contains("unit failure"),
            "stdout is evidence: {evidence}"
        );
    }

    #[tokio::test]
    async fn gate_timeout_is_evidence_backed_fail() {
        let runner = ShellGateRunner::new(std::env::temp_dir());
        let result = runner
            .run(
                "slow",
                &GateKind::Shell {
                    command: "sleep 5".into(),
                    cwd: None,
                    timeout_secs: Some(1),
                },
                None,
            )
            .await
            .expect("gate completes (by timeout)");
        assert_eq!(result.verdict, GateVerdict::Fail);
        assert!(
            result.evidence["stderrTail"]
                .as_str()
                .unwrap()
                .contains("timed out")
        );
    }

    #[tokio::test]
    async fn round_aggregation_and_rework_facts() {
        let runner = ShellGateRunner::new(std::env::temp_dir());
        let pass = runner
            .run(
                "build",
                &GateKind::Shell {
                    command: "true".into(),
                    cwd: None,
                    timeout_secs: Some(5),
                },
                None,
            )
            .await
            .expect("pass");
        let fail = runner
            .run(
                "tests",
                &GateKind::Shell {
                    command: "exit 1".into(),
                    cwd: None,
                    timeout_secs: Some(5),
                },
                None,
            )
            .await
            .expect("fail");
        let mut pass = pass;
        pass.round = 1;
        let mut fail = fail;
        fail.round = 1;
        let round = GateRoundResult {
            results: vec![pass, fail],
        };
        assert!(!round.passed());
        assert_eq!(round.failing().len(), 1);
        assert!(round.summary().contains("tests:Fail"));
    }

    #[tokio::test]
    async fn cwd_must_exist() {
        let runner = ShellGateRunner::new(std::env::temp_dir());
        let err = runner
            .run(
                "misconfig",
                &GateKind::Shell {
                    command: "true".into(),
                    cwd: Some("no/such/dir".into()),
                    timeout_secs: Some(5),
                },
                None,
            )
            .await
            .expect_err("cwd missing");
        assert!(err.to_string().contains("not a directory"));
    }

    #[tokio::test]
    async fn reviewer_gate_rejected_by_shell_runner() {
        let runner = ShellGateRunner::new(std::env::temp_dir());
        let err = runner
            .run(
                "review",
                &GateDef {
                    name: "review".into(),
                    kind: GateKind::AgentReview { agent: None },
                }
                .kind,
                None,
            )
            .await
            .expect_err("reviewer gate needs the engine");
        assert!(err.to_string().contains("cannot evaluate a reviewer gate"));
    }
}
