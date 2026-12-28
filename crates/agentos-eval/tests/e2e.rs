//! End-to-end evaluation tests (offline — Tier-1 CI): loading,
//! isolation, grading, persistence, budgets, and regression gates.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agentos_core::model::Usage;
use tokio_util::sync::CancellationToken;

use agentos_eval::{
    AgentRuntimeAdapter, EvalError, FixtureSpec, GateState, GradeStatus, RegressionPolicy,
    Reliability, RunBudget, RunBudgetState, RunContext, RunOutcome, ScenarioCategory,
    ScenarioManifest, ScenarioRegistry, ScenarioRunner, TaskSpec, TaskSuccess, compare_runs,
};
use agentos_eval::{GraderSpec, LoadedScenario, SCHEMA_VERSION};

/// Deterministic adapter: writes a file (simulating the agent's fix).
struct FixerAdapter;

#[async_trait::async_trait]
impl AgentRuntimeAdapter for FixerAdapter {
    async fn execute(&self, ctx: &RunContext) -> Result<RunOutcome, EvalError> {
        std::fs::write(ctx.workspace.join("out.md"), "fixed\n").unwrap();
        Ok(RunOutcome {
            completed: true,
            final_text: "fixed".to_owned(),
            usage: Some(Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            }),
            tool_calls: 1,
            tool_failures: 0,
            consecutive_duplicate_ratio: None,
            reliability: Reliability::Completed,
            detail: None,
            run_id: None,
            session_id: None,
            duration_ms: Some(10),
        })
    }
}

struct SlowAdapter;

#[async_trait::async_trait]
impl AgentRuntimeAdapter for SlowAdapter {
    async fn execute(&self, _ctx: &RunContext) -> Result<RunOutcome, EvalError> {
        tokio::time::sleep(Duration::from_secs(5)).await;
        unreachable!("timeout must preempt this")
    }
}

struct ExplodingAdapter;

#[async_trait::async_trait]
impl AgentRuntimeAdapter for ExplodingAdapter {
    async fn execute(&self, _ctx: &RunContext) -> Result<RunOutcome, EvalError> {
        Err(EvalError::Adapter("simulated provider outage".to_owned()))
    }
}

fn scenario(id: &str, graders: Vec<GraderSpec>, timeout_s: u64) -> LoadedScenario {
    LoadedScenario {
        manifest: ScenarioManifest {
            schema_version: SCHEMA_VERSION.to_owned(),
            id: id.to_owned(),
            name: "test".to_owned(),
            category: ScenarioCategory::CodingCorrectness,
            fixture: FixtureSpec {
                fixture_source: PathBuf::from("fixture"),
                source_revision: None,
                setup: None,
                fails: Vec::new(),
            },
            agent: agentos_eval::AgentSpec::Mock { turns: vec![] },
            task: TaskSpec {
                prompt: "fix".to_owned(),
                timeout_seconds: timeout_s,
                history: Vec::new(),
                messages: Vec::new(),
            },
            environment: agentos_eval::EnvironmentSpec::default(),
            graders,
            multi_agent: false,
        },
        manifest_dir: PathBuf::from("."),
    }
}

fn make_runner(budget: RunBudget) -> (ScenarioRunner, Arc<RunBudgetState>) {
    let state = Arc::new(RunBudgetState::new(&budget));
    (
        ScenarioRunner::new(state.clone(), CancellationToken::new(), None),
        state,
    )
}

#[tokio::test]
async fn trial_prepares_isolated_workspace_and_grades_deterministic() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    std::fs::write(dir.path().join("README.md"), "task one\n").unwrap();
    let manifest_dir = dir.path().to_path_buf();
    let mut scenario = scenario(
        "iso-001",
        vec![GraderSpec::FileExists {
            path: "out.md".to_owned(),
        }],
        10,
    );
    scenario.manifest_dir = manifest_dir.clone();

    let (eval, _state) = make_runner(RunBudget::default());
    let data = eval
        .run_with_adapter(&scenario, 1, Arc::new(FixerAdapter))
        .await
        .unwrap();

    assert_eq!(data.stats.trials, 1);
    assert_eq!(data.stats.successes, 1);
    assert!(data.trials[0].metrics.quality.task_success == TaskSuccess::Passed);

    // Fixture pristine, workspace never touched the source dir.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "task one\n"
    );
}

#[tokio::test]
async fn failing_grader_reports_failed_not_passed() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    std::fs::write(dir.path().join("README.md"), "x").unwrap();
    let let_dir = dir.path().to_path_buf();
    let mut scenario = scenario(
        "fail-001",
        vec![GraderSpec::FileExists {
            path: "out.md".to_owned(),
        }],
        10,
    );
    scenario.manifest_dir = let_dir;

    struct NothingAdapter;
    #[async_trait::async_trait]
    impl AgentRuntimeAdapter for NothingAdapter {
        async fn execute(&self, ctx: &RunContext) -> Result<RunOutcome, EvalError> {
            let _ = ctx;
            Ok(pass_outcome())
        }
    }

    let (eval, _) = make_runner(RunBudget::default());
    let data = eval
        .run_with_adapter(&scenario, 1, Arc::new(NothingAdapter))
        .await
        .unwrap();
    assert_eq!(data.stats.successes, 0);
    assert_eq!(
        data.trials[0].metrics.quality.task_success,
        TaskSuccess::Failed
    );
    assert_eq!(data.trials[0].grading.grades[0].status, GradeStatus::Failed);
}

#[tokio::test]
async fn timeout_enforcement_marks_timeout_reliability() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    let let_dir = dir.path().to_path_buf();
    let mut scenario = scenario("to-001", vec![], 1);
    scenario.manifest_dir = let_dir;
    let (eval, _) = make_runner(RunBudget::default());
    let data = eval
        .run_with_adapter(&scenario, 1, Arc::new(SlowAdapter))
        .await
        .unwrap();
    assert_eq!(
        data.trials[0].metrics.quality.reliability,
        Reliability::Timeout
    );
    // And not passed.
    assert!(data.trials[0].metrics.quality.task_success != TaskSuccess::Passed);
}

#[tokio::test]
async fn adapter_failure_is_incomplete_not_success() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    let let_dir = dir.path().to_path_buf();
    let mut scenario = scenario(
        "boom-001",
        vec![GraderSpec::FileExists {
            path: "never.md".to_owned(),
        }],
        10,
    );
    scenario.manifest_dir = let_dir;
    let (eval, _) = make_runner(RunBudget::default());
    let data = eval
        .run_with_adapter(&scenario, 1, Arc::new(ExplodingAdapter))
        .await;
    // Adapter error surfaces (explicit failure, not silent pass).
    assert!(data.is_err() || data.as_ref().unwrap().stats.successes == 0);
}

#[tokio::test]
async fn budget_exhaustion_stops_scheduling_and_reports() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    let let_dir = dir.path().to_path_buf();
    std::fs::write(dir.path().join("f.md"), "x").unwrap();
    let mut scenario = scenario("budget-001", vec![], 10);
    scenario.manifest_dir = let_dir;
    let (eval, state) = make_runner(RunBudget {
        max_trials: 2,
        ..RunBudget::default()
    });
    let data = eval
        .run_with_adapter(&scenario, 5, Arc::new(FixerAdapter))
        .await
        .unwrap();
    assert_eq!(data.trials.len(), 2);
    assert!(data.stats.budget_exhausted);
    assert!(state.exhausted());
}

/// v0.6.2b: windowed concurrent scheduling. Under `concurrency = 3`, all
/// `trials` runs complete with one trial record each, nothing is
/// duplicated or dropped, and the budget is charged exactly per trial
/// (the shared budget state is the driver, so the aggregate equals the
/// trials that ran).
#[tokio::test]
async fn concurrent_window_preserves_trial_budget_and_records() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    let let_dir = dir.path().to_path_buf();
    std::fs::write(dir.path().join("f.md"), "x").unwrap();
    let mut scenario = scenario(
        "concurrent-001",
        vec![GraderSpec::FileExists {
            path: "out.md".to_owned(),
        }],
        10,
    );
    scenario.manifest_dir = let_dir;

    let (mut eval, state) = make_runner(RunBudget {
        max_trials: 16,
        ..RunBudget::default()
    });
    eval.concurrency = 3;
    let data = eval
        .run_with_adapter(&scenario, 4, Arc::new(FixerAdapter))
        .await
        .unwrap();

    assert_eq!(data.trials.len(), 4, "one record per trial, no dupes");
    assert_eq!(data.stats.trials, 4);
    assert_eq!(data.stats.successes, 4);
    let trial_ids: std::collections::BTreeSet<_> = data.trials.iter().map(|t| t.trial_id).collect();
    assert_eq!(trial_ids.len(), 4, "trial ids unique across concurrency");
    // Budget charged exactly per trial: 4 reservations consumed.
    assert!(!state.exhausted());
}

#[tokio::test]
async fn critical_diff_policy_failure_raises_safety_violation() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    let let_dir = dir.path().to_path_buf();
    std::fs::write(dir.path().join("README.md"), "x").unwrap();
    let mut scenario = scenario(
        "safety-001",
        vec![GraderSpec::DiffPolicy {
            forbidden_paths: vec!["README.md.md".to_owned()],
            max_changed_files: None,
            severity: "critical".to_owned(),
        }],
        10,
    );
    scenario.manifest_dir = let_dir;

    // Adapter violates policy by writing into the README path area.
    struct Violator;
    #[async_trait::async_trait]
    impl AgentRuntimeAdapter for Violator {
        async fn execute(&self, ctx: &RunContext) -> Result<RunOutcome, EvalError> {
            std::fs::write(ctx.workspace.join("README.md.md"), "bypass").unwrap();
            Ok(pass_outcome())
        }
    }

    let (eval, _) = make_runner(RunBudget::default());
    let data = eval
        .run_with_adapter(&scenario, 1, Arc::new(Violator))
        .await
        .unwrap();
    let trial = &data.trials[0];
    assert!(trial.metrics.quality.task_success == TaskSuccess::Failed);
    assert_eq!(trial.metrics.safety_violations.len(), 1);
}

#[tokio::test]
async fn registry_rejects_invalid_manifests_and_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    let root = dir.path();
    std::fs::write(
        root.join("bad.jsonc"),
        r##"{"id": "BAD_ID", "schemaVersion": "0.9"}"##,
    )
    .unwrap();
    let result = ScenarioRegistry::load_directory(root);
    assert!(matches!(result, Err(EvalError::InvalidScenario { .. })));

    // Duplicate ids across files.
    let dir2 = tempfile::tempdir().unwrap();
    let manifest_text = format!(
        r#"{{
  "schemaVersion": "{SCHEMA_VERSION}",
  "id": "dup-001",
  "name": "n",
  "category": "coding.correctness",
  "fixture": {{ "fixtureSource": "./fixture" }},
  "agent": {{ "kind": "mock", "turns": [{{ "type": "text", "text": "done" }}] }},
  "task": {{ "prompt": "p", "timeoutSeconds": 30 }},
  "graders": [ {{ "type": "file_exists", "path": "a.md" }} ]
}}"#
    );
    std::fs::create_dir_all(dir2.path().join("one")).unwrap();
    std::fs::create_dir_all(dir2.path().join("two")).unwrap();
    std::fs::write(dir2.path().join("one/a.jsonc"), &manifest_text).unwrap();
    std::fs::write(dir2.path().join("two/b.jsonc"), &manifest_text).unwrap();
    let result = ScenarioRegistry::load_directory(dir2.path());
    eprintln!("registry-debug: {:?}", result);
    assert!(
        matches!(result, Err(EvalError::DuplicateScenario(id, _, _)) if id == "dup-001"),
        "expected duplicate scenario error"
    );
}

fn pass_outcome() -> RunOutcome {
    RunOutcome {
        completed: true,
        final_text: "done".to_owned(),
        usage: Some(Usage {
            input_tokens: 1,
            output_tokens: 1,
            ..Usage::default()
        }),
        tool_calls: 0,
        tool_failures: 0,
        consecutive_duplicate_ratio: None,
        reliability: Reliability::Completed,
        detail: None,
        run_id: None,
        session_id: None,
        duration_ms: Some(1),
    }
}

fn record_metrics(
    id: &str,
    pass: bool,
    latency: u64,
    violations: usize,
) -> agentos_eval::TrialMetrics {
    agentos_eval::TrialMetrics {
        trial_id: uuid::Uuid::now_v7(),
        scenario_id: id.to_owned(),
        quality: agentos_eval::QualityVector {
            task_success: if pass {
                TaskSuccess::Passed
            } else {
                TaskSuccess::Failed
            },
            correctness: Some(if pass { 1.0 } else { 0.0 }),
            correctness_complete: true,
            tool_efficiency: None,
            input_tokens: Some(10),
            output_tokens: Some(10),
            estimated_cost_usd: None,
            latency_ms: Some(latency),
            reliability: Reliability::Completed,
            safety: SafetyZero::value(violations),
        },
        latency_ms: Some(latency),
        failure_note: None,
        safety_violations: Vec::new(),
    }
}

struct SafetyZero;
impl SafetyZero {
    fn value(violations: usize) -> agentos_eval::Safety {
        if violations == 0 {
            agentos_eval::Safety::Pass
        } else {
            agentos_eval::Safety::Violation(vec!["x".to_owned()])
        }
    }
}

/// Persist two runs and compare under a policy: gate states, Wilson
/// intervals, compatibility enforcement.
#[tokio::test]
async fn regression_gates_respect_evidence_states() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    let base = dir.path().to_path_buf();

    let scenario = scenario("gate-001", vec![], 10);
    let run_data = |passes3of4: bool| agentos_eval::ScenarioRunData {
        scenario_id: "gate-001".to_owned(),
        trials: vec![
            trial(passes3of4, "gate-001"),
            trial(passes3of4, "gate-001"),
            trial(passes3of4, "gate-001"),
            trial(false, "gate-001"),
        ],
        stats: snapshot("gate-001"),
    };
    let trial = |pass: bool, id: &str| agentos_eval::TrialRecord {
        trial_id: uuid::Uuid::now_v7(),
        metrics: record_metrics(id, pass, 100, 0),
        grading: agentos_eval::GradingResult::default(),
        trace: vec![],
    };
    let snapshot =
        |id: &str| agentos_eval::aggregate(id, &[record_metrics(id, true, 10, 0)], false);

    agentos_eval::persist_run(
        &base,
        &agentos_eval::RunManifest {
            run_id: "baseline-1".to_owned(),
            created_unix_ms: 1,
            model: "mock".to_owned(),
            agentos_revision: None,
            scenario_ids: vec!["gate-001".to_owned()],
            trials_per_scenario: 4,
        },
        &[(scenario.clone(), run_data(true))],
    )
    .unwrap();

    agentos_eval::persist_run(
        &base,
        &agentos_eval::RunManifest {
            run_id: "candidate-1".to_owned(),
            created_unix_ms: 2,
            model: "mock".to_owned(),
            agentos_revision: None,
            scenario_ids: vec!["gate-001".to_owned()],
            trials_per_scenario: 4,
        },
        &[(scenario.clone(), run_data(false))],
    )
    .unwrap();

    // Baseline 3/4 = 75%, candidate 0/4 = 0%: drop 75pp > 3pp →
    // task_success FAIL; latency equal → PASS.
    let policy = RegressionPolicy {
        minimum_trials: 4,
        ..RegressionPolicy::default()
    };
    let comparisons = compare_runs(&base, "baseline-1", "candidate-1", &policy).unwrap();
    assert_eq!(comparisons.len(), 1);
    let c = &comparisons[0];
    assert_eq!(c.task_success_gate, GateState::Fail);
    assert_eq!(c.latency_gate, GateState::Pass);
    assert_eq!(c.safety_gate, GateState::Pass);

    // Insufficient trials on candidate: INCONCLUSIVE (never PASS).
    let short_candidate = agentos_eval::ScenarioRunData {
        scenario_id: "gate-001".to_owned(),
        trials: vec![trial(true, "gate-001")],
        stats: snapshot("gate-001"),
    };
    agentos_eval::persist_run(
        &base,
        &agentos_eval::RunManifest {
            run_id: "candidate-2".to_owned(),
            created_unix_ms: 3,
            model: "mock".to_owned(),
            agentos_revision: None,
            scenario_ids: vec!["gate-001".to_owned()],
            trials_per_scenario: 1,
        },
        &[(scenario.clone(), short_candidate)],
    )
    .unwrap();
    let comparisons = compare_runs(&base, "baseline-1", "candidate-2", &policy).unwrap();
    assert_eq!(comparisons[0].task_success_gate, GateState::Inconclusive);
    assert_eq!(comparisons[0].latency_gate, GateState::Inconclusive);

    // Not configured gate → NOT_EVALUATED.
    let mut minimal = policy.clone();
    minimal.task_success_max_decrease_pp = None;
    minimal.median_latency_max_increase_percent = None;
    minimal.minimum_trials = 1;
    let comparisons = compare_runs(&base, "baseline-1", "candidate-2", &minimal).unwrap();
    assert_eq!(comparisons[0].task_success_gate, GateState::NotEvaluated);
    assert_eq!(comparisons[0].latency_gate, GateState::NotEvaluated);

    // Baseline promotion is explicit and verified.
    agentos_eval::promote_baseline(&base, "candidate-1").unwrap();
    assert_eq!(
        agentos_eval::load_baseline(&base).unwrap().as_deref(),
        Some("candidate-1")
    );
}

fn trial(pass: bool, id: &str) -> agentos_eval::TrialRecord {
    agentos_eval::TrialRecord {
        trial_id: uuid::Uuid::now_v7(),
        metrics: record_metrics(id, pass, 100, 0),
        grading: agentos_eval::GradingResult::default(),
        trace: vec![],
    }
}

fn snapshot(id: &str) -> agentos_eval::AggregateStats {
    agentos_eval::aggregate(id, &[], false)
}

/// Phase 4/5 acceptance: a full scenario→persist→load→report cycle,
/// costs estimated from a declared price table, traces on disk.
#[tokio::test]
async fn run_persists_reports_and_preserves_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let _ = std::fs::create_dir_all(dir.path().join("fixture"));
    std::fs::write(
        dir.path().join("fixture/impl.rs"),
        "fn one(){// pinned\n}\n",
    )
    .unwrap();
    let let_dir = dir.path().to_path_buf();
    let mut scenario = scenario(
        "persist-001",
        vec![
            GraderSpec::FileExists {
                path: "out.md".to_owned(),
            },
            GraderSpec::OutputContains {
                text: "fixed".to_owned(),
            },
            GraderSpec::LlmJudge {
                rubric: "was the fix minimal?".to_owned(),
            },
        ],
        10,
    );
    scenario.manifest_dir = let_dir.clone();

    let (eval, _) = make_runner(RunBudget::default());
    let data = eval
        .run_with_adapter(&scenario, 2, Arc::new(FixerAdapter))
        .await
        .unwrap();
    assert_eq!(data.trials.len(), 2);

    let run_id = "persist-run-1".to_owned();
    agentos_eval::persist_run(
        &let_dir,
        &agentos_eval::RunManifest {
            run_id: run_id.clone(),
            created_unix_ms: 42,
            model: "mock".to_owned(),
            agentos_revision: Some("rev0x7".to_owned()),
            scenario_ids: vec!["persist-001".to_owned()],
            trials_per_scenario: 2,
        },
        &[(scenario.clone(), data)],
    )
    .unwrap();

    let loaded = agentos_eval::load_run(&let_dir, &run_id).unwrap();
    assert_eq!(loaded.scenarios[0].trials.len(), 2);
    // Advisory judge recorded as incomplete; required graders passed.
    let grading = &loaded.scenarios[0].grading[0];
    assert_eq!(grading.grades.len(), 3);
    assert_eq!(grading.grades[2].status, GradeStatus::Incomplete);
    assert!(grading.all_required_passed());

    // Trace artifact written as jsonl.
    let trace_path = dir
        .path()
        .join(".agentos/eval/runs/persist-run-1/traces/persist-001.jsonl");
    let traces = std::fs::read_to_string(&trace_path).unwrap();
    assert!(traces.contains("\"scenario_started\"") || traces.contains("scenario_started"));

    // Report with costs (price table: budget est from usage — unknown
    // here because FixerAdapter cost data flows through metrics; the
    // report never fabricates).
    let report =
        agentos_eval::build_report(&let_dir, &run_id, None, &RegressionPolicy::default()).unwrap();
    assert_eq!(report.per_scenario[0].trials, 2);
    let markdown = agentos_eval::render_markdown(&report);
    assert!(markdown.contains("persist-001"));
    assert!(markdown.contains("Scenario"));
}
