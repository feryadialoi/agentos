//! Offline end-to-end workflow acceptance (§8, offline tier).
//!
//! Real AgentOS agents run the real tool loop against a real git
//! repository; the only stub is the provider (scripted mock turns), so
//! what this proves is the engine itself — not a simulation of it:
//! parallel isolated worktrees, structured communication, controlled
//! integration (merge + conflict → bounded rework), delivery gates,
//! durable approvals, injected-failure recovery, and resume.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos_core::provider::ProviderError;
use agentos_provider::MockTurn;
use agentos_team::approvals::{ApprovalHandler, DenyAllApprovals, StaticApprovalStore};
use agentos_team::comm::MessageKind;
use agentos_team::store::{MemoryWorkflowStore, WorkflowStore};
use agentos_team::{Engine, EngineConfig, TeamConfig, WorkflowPlan, WorkflowReport};

fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "e2e")
        .env("GIT_AUTHOR_EMAIL", "e2e@t")
        .env("GIT_COMMITTER_NAME", "e2e")
        .env("GIT_COMMITTER_EMAIL", "e2e@t")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tmp");
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).expect("dir");
    git(&root, &["init", "-qb", "main"]);
    std::fs::write(root.join("README.md"), "base\n").expect("write");
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "init"]);
    (dir, root)
}

fn head(dir: &Path, ref_: &str) -> String {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", ref_])
        .output()
        .expect("rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A developer's scripted round: write a file, commit it in the task
/// worktree, send a structured artifact handoff, then a final report.
/// Extra paths are appended so tests can add more artifacts.
fn dev_script(
    main_file: &str,
    content: &str,
    branch: &str,
    extra: &[(&str, &str)],
) -> Vec<MockTurn> {
    let mut uses: Vec<(String, serde_json::Value)> = vec![
        (
            "write_file".to_owned(),
            serde_json::json!({"path": main_file, "content": content}),
        ),
        (
            "git_commit".to_owned(),
            serde_json::json!({
                "message": format!("task work on {main_file}"),
                "add_all": true
            }),
        ),
        (
            "workflow_message".to_owned(),
            serde_json::json!({
                "kind": "artifact",
                "text": "committed my task work",
                "artifact": {
                    "branch": branch,
                    "filesTouched": [main_file],
                    "summary": "feature implemented within acceptance"
                }
            }),
        ),
    ];
    for (path, text) in extra {
        uses.push((
            "write_file".to_owned(),
            serde_json::json!({"path": path, "content": text}),
        ));
        uses.push((
            "git_commit".to_owned(),
            serde_json::json!({"message": format!("task work on {path}"), "add_all": true}),
        ));
    }
    vec![
        MockTurn::ToolUses(uses),
        MockTurn::Text("task implementation complete".to_owned()),
    ]
}

fn reviewer_pass_script() -> Vec<MockTurn> {
    vec![MockTurn::Text(
        "{\n  \"verdict\": \"pass\",\n  \"findings\": []\n}".to_owned(),
    )]
}

fn reviewer_bad_script() -> Vec<MockTurn> {
    vec![MockTurn::Text("looks fine to me, LGTM".to_owned())]
}

fn scripts(
    entries: &[(&str, Vec<Vec<MockTurn>>)],
) -> Option<Arc<HashMap<String, Vec<Vec<MockTurn>>>>> {
    Some(Arc::new(
        entries
            .iter()
            .map(|(name, rounds)| ((*name).to_owned(), rounds.clone()))
            .collect(),
    ))
}

fn team() -> TeamConfig {
    TeamConfig::parse(TEAM).expect("team")
}

const TEAM: &str = r#"{
  "name": "e2e-team",
  "defaultModel": "mock/x",
  "agents": [
    { "name": "dev-a", "role": "developer", "isolation": "git_worktree",
      "system": "You implement tasks precisely.",
      "permissions": ["write_file", "edit_file", "git_commit", "git_status", "git_diff",
                      "read_file", "list_files", "grep", "glob"] },
    { "name": "dev-b", "role": "developer", "isolation": "git_worktree",
      "system": "You implement tasks precisely.",
      "permissions": ["write_file", "edit_file", "git_commit", "git_status", "git_diff",
                      "read_file", "list_files", "grep", "glob"] },
    { "name": "rev", "role": "reviewer", "isolation": "shared",
      "permissions": ["read_file", "list_files", "grep", "glob", "git_diff", "git_status"] }
  ],
  "workflow": {
    "maxConcurrent": 4,
    "reworkRounds": 2,
    "maxReworkTasks": 8,
    "taskTimeoutSecs": 120
  },
  "gates": [
    { "name": "marker", "type": "shell",
      "command": "test -f artifacts/a.md -a -f artifacts/b.md",
      "timeoutSecs": 30 },
    { "name": "review", "type": "agent_review" }
  ]
}"#;

const PLAN_TWO_TASKS: &str = r#"{
    "goal": "ship the integration",
    "tasks": [
      {"id":"x1","title":"part-a","description":"write the part A artifact","role":"developer",
       "acceptanceCriteria":["artifacts/a.md exists and carries the produced content"]},
      {"id":"x2","title":"part-b","description":"write the part B artifact","role":"developer",
       "acceptanceCriteria":["artifacts/b.md exists and carries the produced content"]}
    ]
}"#;

fn plan_two_tasks() -> WorkflowPlan {
    WorkflowPlan::parse(PLAN_TWO_TASKS).expect("parses")
}

/// Single task plan (for failure-injection tests). Single developer so
/// the role pool is exactly the scripted agent.
fn plan_one_task() -> WorkflowPlan {
    WorkflowPlan::parse(
        r#"{
    "goal": "ship the integration",
    "tasks": [
      {"id":"x1","title":"part-a","description":"write the part A artifact","role":"developer",
       "acceptanceCriteria":["artifacts/a.md exists"]}
    ]
}"#,
    )
    .expect("parses")
}

/// Team with a single developer (for one-task workflows).
fn single_dev_team() -> TeamConfig {
    let mut team = team();
    team.agents.retain(|a| a.name != "dev-b");
    team
}

async fn run_workflow(
    root: &Path,
    team: TeamConfig,
    plan: WorkflowPlan,
    scripts_map: Option<Arc<HashMap<String, Vec<Vec<MockTurn>>>>>,
    approvals: Arc<dyn ApprovalHandler>,
) -> (WorkflowReport, WorkflowIdSource, Arc<MemoryWorkflowStore>) {
    let mut config = EngineConfig::new(root.to_path_buf());
    config.approvals = approvals;
    config.mock_scripts = scripts_map;
    let store: Arc<MemoryWorkflowStore> = Arc::new(MemoryWorkflowStore::new());
    let engine = Engine::start(team, plan, config, store.clone())
        .await
        .expect("engine");
    let id: agentos_team::WorkflowId = engine.id.clone();
    let report = engine.run().await.expect("workflow runs");
    (report, WorkflowIdSource(id), store)
}

struct WorkflowIdSource(agentos_team::WorkflowId);

impl WorkflowIdSource {
    fn id(&self) -> agentos_team::WorkflowId {
        self.0.clone()
    }
}

#[tokio::test]
async fn parallel_tasks_integrate_and_deliver() {
    let (_dir, root) = repo();
    let base = head(&root, "main");

    let map = scripts(&[
        (
            "dev-a",
            vec![dev_script(
                "artifacts/a.md",
                "dev-a work\n",
                "agentos/task-x1",
                &[],
            )],
        ),
        (
            "dev-b",
            vec![dev_script(
                "artifacts/b.md",
                "dev-b work\n",
                "agentos/task-x2",
                &[],
            )],
        ),
        ("rev", vec![reviewer_pass_script()]),
    ]);
    let (report, id_source, store) = run_workflow(
        &root,
        team(),
        plan_two_tasks(),
        map,
        Arc::new(DenyAllApprovals::default()),
    )
    .await;
    let id = id_source.id();

    assert_eq!(
        report.phase,
        agentos_team::WorkflowPhase::Completed,
        "workflow completed: {:?}",
        report
    );
    assert!(
        report.unresolved.is_empty(),
        "unresolved: {:?}",
        report.unresolved
    );
    // Deliverables: both parallel artifacts landed, tests passed, and
    // the working branch advanced to the integration tip.
    for file in ["artifacts/a.md", "artifacts/b.md"] {
        assert!(
            report.changed_files.iter().any(|f| f == file),
            "changed files {file:?}: {:?}",
            report.changed_files
        );
        let on_disk = std::fs::read_to_string(root.join(file)).expect("file");
        assert!(on_disk.contains("work"), "content: {on_disk}");
    }
    let tip = report.integration_tip.clone().expect("tip");
    assert!(base != tip);
    assert_eq!(head(&root, "main"), tip);

    // Structured communication is durable and typed.
    let messages = store.list_messages(&id, None).await.expect("messages");
    assert!(
        messages
            .iter()
            .any(|m| m.kind == MessageKind::ArtifactHandoff && m.to == "supervisor"),
        "artifact envelopes persisted: {messages:?}"
    );

    // Gate evidence recorded from real executions.
    let gates = store.list_gate_results(&id).await.expect("gates");
    assert!(gates.iter().any(|g| g.gate == "marker"), "shell gate ran");
    assert!(gates.iter().any(|g| g.gate == "review"), "review gate ran");
    assert!(
        gates
            .iter()
            .all(|g| matches!(g.verdict, agentos_team::events::GateVerdict::Pass))
    );

    // Worktrees cleaned up after successful integration.
    let worktrees = root.join(".agentos").join("worktrees");
    assert!(
        worktrees
            .read_dir()
            .map(|mut d| d.next().is_none())
            .unwrap_or(true),
        "no stale worktrees after delivery"
    );

    // The event log is a total order with real transitions.
    let events = store.list_events(&id).await.expect("events");
    assert!(events.len() > 4, "events recorded: {}", events.len());
    assert!(events.iter().any(|(_, e)| matches!(e,
        agentos_team::events::WorkflowEvent::TaskAssigned { task_id, .. } if task_id == "x1")));
}

#[tokio::test]
async fn delivery_requires_explicit_approval_and_denies_by_default() {
    let (_dir, root) = repo();
    let base_main = head(&root, "main");

    let mut team = team();
    team.workflow.approvals = vec!["deliver".into()];
    let map = scripts(&[
        (
            "dev-a",
            vec![dev_script(
                "artifacts/a.md",
                "work a\n",
                "agentos/task-x1",
                &[],
            )],
        ),
        (
            "dev-b",
            vec![dev_script(
                "artifacts/b.md",
                "work b\n",
                "agentos/task-x2",
                &[],
            )],
        ),
        ("rev", vec![reviewer_pass_script()]),
    ]);

    let (report, _id_source, store) = run_workflow(
        &root,
        team,
        plan_two_tasks(),
        map,
        Arc::new(DenyAllApprovals::default()),
    )
    .await;
    // Integration worked; only the high-impact advance was denied.
    assert_eq!(
        report.phase,
        agentos_team::WorkflowPhase::Failed,
        "denied delivery must fail the workflow honestly"
    );
    assert!(
        report.unresolved.iter().any(|u| u.contains("approval")),
        "unresolved names the approval: {:?}",
        report.unresolved
    );
    assert_eq!(head(&root, "main"), base_main, "working branch untouched");
    // Deliverable artifacts persisted on the integration branch.
    for file in ["artifacts/a.md", "artifacts/b.md"] {
        assert!(
            report.changed_files.contains(&file.to_owned()),
            "{file} on integration branch"
        );
    }
    let _ = store;
}

#[tokio::test]
async fn approved_delivery_fully_lands_the_deliverable() {
    let (_dir, root) = repo();
    let mut team = team();
    team.workflow.approvals = vec!["deliver".into()];
    let map = scripts(&[
        (
            "dev-a",
            vec![dev_script(
                "artifacts/a.md",
                "work a\n",
                "agentos/task-x1",
                &[],
            )],
        ),
        (
            "dev-b",
            vec![dev_script(
                "artifacts/b.md",
                "work b\n",
                "agentos/task-x2",
                &[],
            )],
        ),
        ("rev", vec![reviewer_pass_script()]),
    ]);
    let (report, _id_source, _store) = run_workflow(
        &root,
        team,
        plan_two_tasks(),
        map,
        Arc::new(StaticApprovalStore::approve_all()),
    )
    .await;
    assert_eq!(
        report.phase,
        agentos_team::WorkflowPhase::Completed,
        "approved delivery completes: {:?}",
        report
    );
    assert_eq!(head(&root, "main"), report.integration_tip.expect("tip"));
    assert!(root.join("artifacts/a.md").exists());
    assert!(root.join("artifacts/b.md").exists());
}

#[tokio::test]
async fn cancel_ends_a_workflow_parked_on_an_approval() {
    let (_dir, root) = repo();
    let base_main = head(&root, "main");
    let mut team = team();
    team.workflow.approvals = vec!["deliver".into()];
    let map = scripts(&[
        (
            "dev-a",
            vec![dev_script(
                "artifacts/a.md",
                "work a\n",
                "agentos/task-x1",
                &[],
            )],
        ),
        (
            "dev-b",
            vec![dev_script(
                "artifacts/b.md",
                "work b\n",
                "agentos/task-x2",
                &[],
            )],
        ),
        ("rev", vec![reviewer_pass_script()]),
    ]);
    let store: Arc<MemoryWorkflowStore> = Arc::new(MemoryWorkflowStore::new());
    let mut config = EngineConfig::new(root.to_path_buf());
    config.mock_scripts = map;
    // An operator who never answers: the wait only ends by cancel.
    config.approvals = Arc::new(agentos_team::PollingApprovals {
        store: store.clone(),
        poll: std::time::Duration::from_millis(20),
    });
    let cancel = config.cancellation.clone();
    let engine = Engine::start(team, plan_two_tasks(), config, store.clone())
        .await
        .expect("engine");
    let id = engine.id.clone();
    let run = tokio::spawn(engine.run());

    // Wait until the delivery approval is parked.
    let parked = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let pending = store.pending_approvals(&id).await.expect("pending");
            if let Some(request) = pending.into_iter().next() {
                return request;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("delivery approval parks");
    assert_eq!(parked.action_kind, "deliver");

    cancel.cancel();
    let report = tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("cancel ends the approval wait promptly")
        .expect("join")
        .expect("workflow ends without an engine error");
    assert_eq!(
        report.phase,
        agentos_team::WorkflowPhase::Cancelled,
        "{report:?}"
    );
    assert_eq!(head(&root, "main"), base_main, "nothing delivered");
    assert!(
        !report
            .unresolved
            .iter()
            .any(|u| u.contains("pending approval")),
        "the approval is closed, not left pending: {:?}",
        report.unresolved
    );

    // Durably closed as cancelled: neither approved nor rejected by anyone.
    let closed = store
        .get_approval(&id, &parked.id)
        .await
        .expect("read")
        .expect("row");
    let decision = closed.decision.expect("closed");
    assert!(decision.cancelled, "{decision:?}");
    assert!(!decision.approved);
    assert_eq!(
        decision.authority,
        agentos_team::ApprovalDecision::CANCELLED_AUTHORITY
    );
    assert!(
        store
            .pending_approvals(&id)
            .await
            .expect("pending")
            .is_empty()
    );

    // The usual terminal event, after the approval's closing event.
    let events = store.list_events(&id).await.expect("events");
    let closed_at = events
        .iter()
        .position(|(_, e)| {
            matches!(e, agentos_team::events::WorkflowEvent::ApprovalDecided {
                fingerprint, approved: false, authority, cancelled: true, ..
            } if *fingerprint == parked.id && authority == "workflow-cancelled")
        })
        .expect("approval closing event");
    let terminal_at = events
        .iter()
        .position(|(_, e)| {
            matches!(
                e,
                agentos_team::events::WorkflowEvent::WorkflowTerminal {
                    phase: agentos_team::WorkflowPhase::Cancelled,
                    ..
                }
            )
        })
        .expect("cancelled terminal event");
    assert!(closed_at < terminal_at);
}

#[tokio::test]
async fn conflict_resolves_via_bounded_occurrence() {
    let (_dir, root) = repo();
    // Conflicting edit: both agents rewrite the tracked README from the
    // same base; integration rework (round 2) rewrites it on top of the
    // merged integration state and lands deterministically.
    let map = scripts(&[
        (
            "dev-a",
            vec![dev_script(
                "README.md",
                "version-a\n",
                "agentos/task-x1",
                &[("artifacts/a.md", "work a\n")],
            )],
        ),
        (
            "dev-b",
            vec![dev_script(
                "README.md",
                "version-b\n",
                "agentos/task-x2",
                &[("artifacts/b.md", "work b\n")],
            )],
        ),
        ("rev", vec![reviewer_pass_script()]),
    ]);
    let mut team = team();
    team.workflow.max_concurrent = 1; // deterministic merge order
    let (report, _id_source, _store) = run_workflow(
        &root,
        team,
        plan_two_tasks(),
        map,
        Arc::new(DenyAllApprovals::default()),
    )
    .await;
    assert!(
        report.metrics.conflicts >= 1,
        "the conflict was detected, not silently merged: {:?}",
        report
    );
    assert!(report.metrics.rework_rounds >= 1, "bounded rework used");
    assert_eq!(report.phase, agentos_team::WorkflowPhase::Completed);
    let readme = std::fs::read_to_string(root.join("README.md")).expect("readme");
    assert!(
        readme.starts_with("version-"),
        "one of the two versions owns the file after rework: {readme}"
    );
    assert!(root.join("artifacts/a.md").exists());
    assert!(root.join("artifacts/b.md").exists());
}

#[tokio::test]
async fn injected_failure_recovers_through_bounded_rework() {
    let (_dir, root) = repo();
    let map = scripts(&[
        (
            "dev-a",
            vec![
                vec![MockTurn::Raw(vec![Err(ProviderError::Protocol(
                    "simulated infra outage".into(),
                ))])],
                dev_script("artifacts/a.md", "work a\n", "agentos/task-x1", &[]),
            ],
        ),
        ("rev", vec![reviewer_pass_script()]),
    ]);
    let mut team = single_dev_team();
    team.gates[0].kind = agentos_team::GateKind::Shell {
        command: "test -f artifacts/a.md".into(),
        cwd: None,
        timeout_secs: Some(30),
    };
    let (report, _id_source, _store) = run_workflow(
        &root,
        team,
        plan_one_task(),
        map,
        Arc::new(DenyAllApprovals::default()),
    )
    .await;
    assert_eq!(
        report.phase,
        agentos_team::WorkflowPhase::Completed,
        "{report:?}"
    );
    assert_eq!(
        report.metrics.task_executions, 2,
        "one injected failure + one successful re-execution"
    );
    assert!(report.metrics.rework_rounds >= 1, "rework recorded");
    let x1 = report
        .tasks
        .iter()
        .find(|t| t.task_id == "x1")
        .expect("task");
    assert!(x1.attempts >= 2, "attempts recorded run history: {x1:?}");
    assert!(root.join("artifacts/a.md").exists());
}

#[tokio::test]
async fn scheduled_workflow_recovers_from_mid_run_interruption() {
    let (_dir, root) = repo();
    let team = team();
    let plan = plan_two_tasks();
    let store: Arc<MemoryWorkflowStore> = Arc::new(MemoryWorkflowStore::new());
    let id = agentos_team::WorkflowId::new();

    // Hand-built durable snapshot: workflow mid-run; x1 running, x2 pending.
    let record = agentos_team::store::WorkflowRecord::new(
        id.clone(),
        plan.clone(),
        team.clone(),
        agentos_team::now_ms(),
    );
    store.create_workflow(&record).await.expect("create");
    {
        let mut tasks: Vec<agentos_team::store::TaskRecord> = record
            .plan
            .tasks
            .iter()
            .map(|def| agentos_team::store::TaskRecord::new(def.clone(), agentos_team::now_ms()))
            .collect();
        let x1 = tasks.iter_mut().find(|t| t.def.id == "x1").expect("x1");
        x1.state = agentos_team::TaskState::Running;
        x1.started_at_ms = Some(agentos_team::now_ms() - 1_000);
        x1.detail = "agent started".into();
        x1.assigned_to = Some("dev-a".into());
        store.put_tasks(&id, &tasks).await.expect("put");
    }

    let map = scripts(&[
        (
            "dev-a",
            vec![dev_script(
                "artifacts/a.md",
                "work a\n",
                "agentos/task-x1",
                &[],
            )],
        ),
        (
            "dev-b",
            vec![dev_script(
                "artifacts/b.md",
                "work b\n",
                "agentos/task-x2",
                &[],
            )],
        ),
        ("rev", vec![reviewer_pass_script()]),
    ]);
    let mut config = EngineConfig::new(root.to_path_buf());
    config.mock_scripts = map;
    config.approvals = Arc::new(DenyAllApprovals::default());
    let engine = Engine::resume(&id, config, store.clone())
        .await
        .expect("recovered engine");
    let report = engine.run().await.expect("recovered workflow completes");

    assert_eq!(report.phase, agentos_team::WorkflowPhase::Completed);
    let events = store.list_events(&id).await.expect("events");
    assert!(
        events.iter().any(|(_, e)| matches!(e,
            agentos_team::events::WorkflowEvent::RecoveryInterrupted { task_id, .. } if task_id == "x1")),
        "interruption surfaced honestly: {events:?}"
    );
    let transitions = store.list_transitions(&id).await.expect("transitions");
    assert!(
        transitions
            .iter()
            .any(|t| t.reason.contains("interrupted_by_recovery")),
        "audit trail pins the recovery transition"
    );
    assert!(root.join("artifacts/a.md").exists());
    assert!(root.join("artifacts/b.md").exists());
}

#[tokio::test]
async fn broken_reviewer_fails_honest_and_escalates_after_bounds() {
    let (_dir, root) = repo();
    let map = scripts(&[
        (
            "dev-a",
            vec![dev_script(
                "artifacts/a.md",
                "work a\n",
                "agentos/task-x1",
                &[],
            )],
        ),
        ("rev", vec![reviewer_bad_script()]),
    ]);
    let mut team = single_dev_team();
    team.workflow.rework_rounds = 1;
    team.gates[0].kind = agentos_team::GateKind::Shell {
        command: "test -f artifacts/a.md".into(),
        cwd: None,
        timeout_secs: Some(30),
    };
    let (report, id_source, store) = run_workflow(
        &root,
        team,
        plan_one_task(),
        map,
        Arc::new(DenyAllApprovals::default()),
    )
    .await;
    let id = id_source.id();
    assert_eq!(
        report.phase,
        agentos_team::WorkflowPhase::Failed,
        "bad reviewer output is evidence-backed FAIL, not a silent pass"
    );
    let review_gates: Vec<_> = store
        .list_gate_results(&id)
        .await
        .expect("gates")
        .into_iter()
        .filter(|g| g.gate == "review")
        .collect();
    assert!(
        review_gates.len() >= 2,
        "review rounds bounded: {review_gates:?}"
    );
    assert!(
        review_gates
            .iter()
            .all(|g| triggers_fail(&g.evidence["responseError"])),
        "each review round failed on parse evidence"
    );
    assert!(
        report
            .unresolved
            .iter()
            .any(|u| u.contains("quality gates failed")),
        "escalation named: {:?}",
        report.unresolved
    );
}

fn triggers_fail(evidence: &serde_json::Value) -> bool {
    evidence
        .as_str()
        .map(|s| s.contains("reviewer JSON parse error") || s.contains("no JSON"))
        .unwrap_or(false)
}

/// The SQLite backend is the durable store: run the parallel workflow
/// against it, then REOPEN the store from disk and verify the workflow
/// record, task rows, audit transitions, coordination messages and gate
/// evidence all survived the process boundary (ADR 0033).
#[tokio::test]
async fn sqlite_backend_endures_across_reopen() {
    let (_dir, root) = repo();
    let db_dir = tempfile::tempdir().expect("db dir");
    let db_path = db_dir.path().join("workflows.sqlite3");

    let map = scripts(&[
        (
            "dev-a",
            vec![dev_script(
                "artifacts/a.md",
                "work a\n",
                "agentos/task-x1",
                &[],
            )],
        ),
        ("rev", vec![reviewer_pass_script()]),
    ]);
    let mut team = single_dev_team();
    team.gates[0].kind = agentos_team::GateKind::Shell {
        command: "test -f artifacts/a.md".into(),
        cwd: None,
        timeout_secs: Some(30),
    };

    let mut config = EngineConfig::new(root.to_path_buf());
    config.approvals = Arc::new(DenyAllApprovals::default());
    config.mock_scripts = map;
    let store: Arc<dyn WorkflowStore> = Arc::new(
        agentos_team::SqliteWorkflowStore::open(db_path.to_str().expect("path"))
            .await
            .expect("open"),
    );
    let engine = Engine::start(team, plan_one_task(), config, store.clone())
        .await
        .expect("engine");
    let id = engine.id.clone();
    let report = engine.run().await.expect("workflow runs");
    assert_eq!(
        report.phase,
        agentos_team::WorkflowPhase::Completed,
        "task {report:?}"
    );
    drop(store);
    drop(report);

    // Reopen from disk: everything durable is there.
    let reopened: Arc<dyn WorkflowStore> = Arc::new(
        agentos_team::SqliteWorkflowStore::open(db_path.to_str().expect("path"))
            .await
            .expect("reopen"),
    );
    let record = reopened
        .get_workflow(&id)
        .await
        .expect("get")
        .expect("record");
    assert_eq!(record.goal, "ship the integration");
    assert_eq!(record.phase, agentos_team::WorkflowPhase::Completed);

    let tasks = reopened.get_tasks(&id).await.expect("tasks");
    let x1 = tasks.iter().find(|t| t.def.id == "x1").expect("task row");
    assert_eq!(x1.state, agentos_team::TaskState::Completed);
    assert!(x1.integrated, "integration state survived: {x1:?}");
    assert!(x1.attempts >= 1);

    let transitions = reopened.list_transitions(&id).await.expect("transitions");
    assert!(
        transitions.len() >= 4,
        "full transition trail persisted: {transitions:?} (pending→ready→assigned→running→completed)"
    );
    for state in [
        agentos_team::TaskState::Ready,
        agentos_team::TaskState::Assigned,
        agentos_team::TaskState::Running,
        agentos_team::TaskState::Completed,
    ] {
        assert!(
            transitions.iter().any(|t| t.to == state),
            "transition to {state:?} recorded",
        );
    }

    let messages = reopened.list_messages(&id, None).await.expect("messages");
    assert!(
        messages
            .iter()
            .any(|m| m.kind == MessageKind::ArtifactHandoff),
        "structured communication persisted"
    );

    let gates = reopened.list_gate_results(&id).await.expect("gates");
    assert!(
        gates.iter().any(|g| g.gate == "marker"),
        "gate evidence persisted"
    );
    assert!(gates.iter().any(|g| g.gate == "review"));

    let events = reopened.list_events(&id).await.expect("events");
    assert!(
        events.len() >= 4,
        "workflow events persisted with seq numbers"
    );
    let ordered = events.windows(2).all(|w| w[0].0 < w[1].0);
    assert!(ordered, "event sequence numbers are monotonic");
}
