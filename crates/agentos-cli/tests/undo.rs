//! `agentos undo` as a person runs it.

use std::path::Path;
use std::sync::Arc;

use agentos_core::ids::RunId;
use agentos_core::tool::ToolContext;
use agentos_tools::{ToolRegistry, WriteFileTool};

/// What the command prints, and whether it succeeded.
fn undo(workspace: &Path) -> (String, bool) {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_agentos"));
    let output = command.arg("undo").current_dir(workspace).output().unwrap();
    let printed = String::from_utf8(output.stdout).unwrap();
    (printed, output.status.success())
}

// spec: coding-harness.R-016, coding-harness.R-017, coding-harness.R-018
#[tokio::test]
async fn it_names_every_file_and_says_what_it_does_not_cover() {
    let dir = tempfile::tempdir().unwrap();
    let not_covered = "Changes made by shell commands or subagents are not covered.";
    let (printed, ok) = undo(dir.path());
    assert!(
        ok && printed.starts_with("Nothing to undo in "),
        "{printed}"
    );
    assert!(printed.contains(not_covered));

    std::fs::write(dir.path().join("old.txt"), "old").unwrap();
    let mut tools = ToolRegistry::new();
    let write_file = WriteFileTool::new(dir.path()).unwrap().undoable(true);
    tools.register(Arc::new(write_file)).unwrap();
    let run = tools.for_run(RunId::new()).unwrap();
    for name in ["mine.txt", "new.txt", "old.txt"] {
        let input = serde_json::json!({ "path": name, "content": "by the run" });
        let context = ToolContext {
            workspace: Default::default(),
            cancellation: Default::default(),
            approval: None,
            caller: None,
            owner: false,
        };
        let tool = run.get("write_file").unwrap();
        tool.execute(&input, &context).await.unwrap();
    }
    std::fs::write(dir.path().join("mine.txt"), "by a person").unwrap();

    let (printed, ok) = undo(dir.path());
    let expected = "restored  old.txt\ndeleted   new.txt\nleft      mine.txt (changed since)\n";
    assert_eq!(printed, format!("{expected}{not_covered}\n"));
    assert!(!ok, "a file was left");
}
