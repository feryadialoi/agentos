//! Which tools run again by themselves after a restart cut them off.

use std::collections::BTreeSet;
use std::sync::Arc;

use agentos_core::Tool;
use agentos_knowledge::engine::KnowledgeEngine;
use agentos_knowledge::scope::ResolutionInput;
use agentos_server::questions::{AskUserTool, QuestionBoard};
use agentos_server::reminders::{ReminderStore, reminder_tools};

/// The list in the spec. Add a tool only when a second run of it does no
/// more than the first.
const REPEATABLE: [&str; 13] = [
    "ask_user",
    "git_diff",
    "git_status",
    "glob",
    "grep",
    "knowledge_list",
    "knowledge_read",
    "knowledge_search",
    "list_files",
    "load_skill",
    "memory_recall",
    "read_file",
    "reminder_list",
];

// spec: durable-execution.R-008
#[tokio::test]
async fn only_the_listed_tools_are_repeatable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
    let ran = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status()
        .expect("git");
    assert!(ran.success());

    let shell = agentos_tools::ShellTool::new(&root).expect("shell");
    let mut tools: Vec<Arc<dyn Tool>> = shell.for_run(agentos_core::ids::RunId::new());
    tools.extend::<[Arc<dyn Tool>; 10]>([
        Arc::new(agentos_tools::ReadFileTool::new(&root).expect("read_file")),
        Arc::new(agentos_tools::ListFilesTool::new(&root).expect("list_files")),
        Arc::new(agentos_tools::GlobTool::new(&root).expect("glob")),
        Arc::new(agentos_tools::GrepTool::new(&root).expect("grep")),
        Arc::new(agentos_tools::GitStatusTool::new(&root).expect("git_status")),
        Arc::new(agentos_tools::GitDiffTool::new(&root).expect("git_diff")),
        Arc::new(agentos_tools::GitCommitTool::new(&root).expect("git_commit")),
        Arc::new(agentos_tools::WriteFileTool::new(&root).expect("write_file")),
        Arc::new(agentos_tools::EditFileTool::new(&root).expect("edit_file")),
        Arc::new(agentos_tools::TaskListTool::new()),
    ]);
    tools.push(Arc::new(agentos_skills::LoadSkillTool::new(Vec::new())));
    tools.push(Arc::new(AskUserTool::new(Arc::new(QuestionBoard::new()))));
    let reminders = ReminderStore::open(&root.join("reminders.sqlite3")).await;
    tools.extend(reminder_tools(Arc::new(reminders.expect("reminders"))));
    let memory = agentos_memory::LocalMemory::open(&root.join("memory.sqlite3")).await;
    tools.extend(agentos_memory::memory_tools(Arc::new(
        memory.expect("memory"),
    )));
    let scope = agentos_knowledge::scope::resolve(ResolutionInput {
        cwd: &root,
        workspace: &root,
        home: &root,
        project: None,
    })
    .expect("scope");
    let knowledge = KnowledgeEngine::new(scope, &root);
    tools.extend(agentos_knowledge::tool::KnowledgeTools::new(knowledge).all());

    let repeatable: BTreeSet<&str> = tools
        .iter()
        .filter(|tool| tool.repeatable())
        .map(|tool| tool.name())
        .collect();
    assert_eq!(repeatable, BTreeSet::from(REPEATABLE));

    // These are marked read-only because they need no approval. They act.
    for acts in [
        "reminder_set",
        "reminder_cancel",
        "memory_remember",
        "memory_forget",
    ] {
        assert!(tools.iter().any(|tool| tool.name() == acts), "{acts}");
    }
}
