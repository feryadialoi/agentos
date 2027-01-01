//! Background commands, the task list and undo, through the tools of a run.
#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentos_core::ids::RunId;
use agentos_core::tool::{Tool, ToolContext, ToolError};
use agentos_tools::host::{MessageWaiting, heeding_messages, show_output};
use agentos_tools::undo::{Undone, undo};
use agentos_tools::{EditFileTool, ShellTool, TaskListTool, ToolRegistry, WriteFileTool};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn all_runs(root: &Path) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    let tools: [Arc<dyn Tool>; 4] = [
        Arc::new(ShellTool::new(root).unwrap()),
        Arc::new(TaskListTool::new()),
        Arc::new(WriteFileTool::new(root).unwrap().undoable(true)),
        Arc::new(EditFileTool::new(root).unwrap().undoable(true)),
    ];
    for tool in tools {
        registry.register(tool).unwrap();
    }
    registry
}

fn one_run(root: &Path) -> ToolRegistry {
    all_runs(root).for_run(RunId::new()).unwrap()
}

async fn call(run: &ToolRegistry, tool: &str, input: Value) -> Result<String, ToolError> {
    let context = ToolContext {
        workspace: Default::default(),
        cancellation: CancellationToken::new(),
        approval: None,
        caller: None,
        owner: false,
    };
    let output = run.get(tool).unwrap().execute(&input, &context).await;
    output.map(|output| output.content)
}

async fn start(run: &ToolRegistry, command: &str) -> String {
    let input = json!({ "command": command, "background": true });
    call(run, "shell", input).await.unwrap()
}

/// On the terminal of the chat a command such as `sudo` asks for a password
/// that nobody is shown, and waits for it. In a session of its own it has no
/// terminal and fails at once.
#[tokio::test]
async fn a_command_has_no_terminal_to_ask_on() {
    for background in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let run = one_run(dir.path());
        let command = "echo $$ > part; mv part pid; exec sleep 300";
        let input = json!({ "command": command, "background": background });
        let running = async {
            call(&run, "shell", input).await.unwrap();
            std::future::pending::<()>().await
        };
        let started = async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(dir.path().join("pid")) {
                    let pid = pid.trim().parse().unwrap();
                    // SAFETY: getsid only reads the session of a process.
                    return unsafe { (libc::getsid(pid), libc::getsid(0)) };
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let (session, own) = tokio::select! {
            () = running => unreachable!(),
            sessions = started => sessions,
        };
        assert!(session > 0);
        assert_ne!(session, own, "background: {background}");
    }
}

/// Waits for the end of `id` and returns all it printed since the last read.
async fn until_the_end(run: &ToolRegistry, id: &str) -> String {
    let mut told = String::new();
    loop {
        let input = json!({ "id": id, "wait_secs": 20 });
        let report = call(run, "background_command", input).await.unwrap();
        told.push_str(&report);
        if !report.contains("is running") {
            return told;
        }
    }
}

/// Whether `pid` runs. A killed child of ours is no longer there once reaped.
fn is_alive(pid: &str) -> bool {
    let ps = std::process::Command::new("ps").args(["-p", pid]).output();
    ps.unwrap().status.success()
}

async fn eventually(what: &str, holds: impl Fn() -> bool) {
    let started = Instant::now();
    while !holds() {
        assert!(started.elapsed() < Duration::from_secs(15), "not {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// spec: coding-harness.R-014
#[tokio::test]
async fn a_background_command_is_read_while_it_runs_and_its_end_is_told_once() {
    let dir = tempfile::tempdir().unwrap();
    let run = one_run(dir.path());
    let started = Instant::now();
    let command = "echo first; until [ -e go ]; do sleep 0.05; done; echo last >&2; exit 3";
    assert!(start(&run, command).await.contains("b1"));
    assert!(started.elapsed() < Duration::from_secs(5));

    let read = json!({ "id": "b1", "wait_secs": 20 });
    let report = call(&run, "background_command", read).await.unwrap();
    assert!(report.contains("is running") && report.contains("first"));
    assert!(run.take_notices().is_empty());
    assert!(run.after_compaction()[0].contains("Still running: b1"));

    std::fs::write(dir.path().join("go"), "").unwrap();
    let mut notices = Vec::new();
    while notices.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(20), "never told");
        tokio::time::sleep(Duration::from_millis(20)).await;
        notices = run.take_notices();
    }
    assert!(notices[0].contains("b1") && notices[0].contains("ended with exit code 3"));
    assert!(run.take_notices().is_empty() && run.after_compaction().is_empty());

    // Only what is new, standard error too.
    let rest = until_the_end(&run, "b1").await;
    assert!(rest.contains("last") && !rest.contains("first\n"), "{rest}");
}

// spec: coding-harness.R-014
#[tokio::test]
async fn stopping_ends_the_command_with_all_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let run = one_run(dir.path());
    start(&run, "sleep 300 & echo $!; wait").await;
    let read = json!({ "id": "b1", "wait_secs": 20 });
    let report = call(&run, "background_command", read).await.unwrap();
    let child = report.lines().last().unwrap().to_owned();
    assert!(is_alive(&child), "{report}");

    let stop = json!({ "id": "b1", "action": "stop" });
    let report = call(&run, "background_command", stop).await.unwrap();
    assert!(report.contains("was stopped"), "{report}");
    eventually("stopped", || !is_alive(&child)).await;
    // The model stopped it itself, so it needs no notice.
    assert!(run.take_notices().is_empty());

    // With time to clean up.
    let polite = "trap 'sleep 0.3; echo cleaned; exit' TERM; echo up; while :; do sleep 0.1; done";
    start(&run, polite).await;
    let read = json!({ "id": "b2", "wait_secs": 20 });
    call(&run, "background_command", read).await.unwrap();
    let stop = json!({ "id": "b2", "action": "stop" });
    let report = call(&run, "background_command", stop).await.unwrap();
    assert!(report.contains("cleaned"), "{report}");

    let unknown = json!({ "id": "b7" });
    let error = call(&run, "background_command", unknown).await.unwrap_err();
    assert!(error.to_string().contains("there are: b1, b2"));
}

// spec: coding-harness.R-015
#[tokio::test]
async fn the_end_of_the_run_ends_its_background_commands() {
    let dir = tempfile::tempdir().unwrap();
    let run = one_run(dir.path());
    // It does not listen to a polite request.
    start(&run, "trap '' TERM; echo $$; while :; do sleep 0.2; done").await;
    let read = json!({ "id": "b1", "wait_secs": 20 });
    let report = call(&run, "background_command", read).await.unwrap();
    let pid = report.lines().last().unwrap().to_owned();
    assert!(is_alive(&pid), "{report}");
    drop(run);
    eventually("ended", || !is_alive(&pid)).await;
}

// spec: coding-harness.R-020
#[tokio::test]
async fn a_message_ends_the_wait_and_not_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let run = one_run(dir.path());
    // A message waits already: the model asked for the tool meanwhile.
    let waiting: MessageWaiting = Arc::new(|| Box::pin(std::future::ready(())));
    let started = Instant::now();

    // A short command is not worth moving.
    let quick = call(&run, "shell", json!({ "command": "echo quick" }));
    let quick = heeding_messages(waiting.clone(), quick).await.unwrap();
    assert!(quick.contains("quick") && !quick.contains("background"));

    let long = json!({ "command": "echo one; until [ -e go ]; do sleep 0.05; done; echo two" });
    let long = call(&run, "shell", long);
    let long = heeding_messages(waiting.clone(), long).await.unwrap();
    assert!(long.contains("wrote a message") && long.contains("background as b1"));

    let read = json!({ "id": "b1", "wait_secs": 60 });
    let read = call(&run, "background_command", read);
    let read = heeding_messages(waiting, read).await.unwrap();
    assert!(read.contains("is running"), "{read}");
    assert!(started.elapsed() < Duration::from_secs(20));

    std::fs::write(dir.path().join("go"), "").unwrap();
    assert!(until_the_end(&run, "b1").await.contains("two"));
}

#[tokio::test]
async fn a_running_command_is_moved_to_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let run = one_run(dir.path());
    // Runs `command`, and moves it once it has printed something.
    let move_away = async |command: &str| {
        let leave = Arc::new(Notify::new());
        let printed = {
            let leave = leave.clone();
            Arc::new(move |_: &[u8]| leave.notify_waiters())
        };
        let shell = call(&run, "shell", json!({ "command": command }));
        show_output(printed, Some(leave), shell).await.unwrap()
    };

    // It goes on where it was, and nothing it prints is lost.
    let told = move_away("echo one; sleep 0.5; echo two; echo bad >&2; exit 3").await;
    assert!(
        told.contains("background as b1") && told.contains("one"),
        "{told}"
    );
    let rest = until_the_end(&run, "b1").await;
    assert!(rest.contains("two") && rest.contains("bad"), "{rest}");
    let again = rest.lines().any(|line| line == "one");
    assert!(rest.contains("ended with exit code 3") && !again, "{rest}");

    // It can be stopped, and the end of the run ends it too.
    let told = move_away("echo $$; exec sleep 60").await;
    let pid = told.lines().last().unwrap().to_owned();
    assert!(is_alive(&pid), "{told}");
    let stop = json!({ "id": "b2", "action": "stop" });
    let stopped = call(&run, "background_command", stop).await.unwrap();
    assert!(stopped.contains("was stopped"), "{stopped}");
    let told = move_away("echo $$; exec sleep 60").await;
    let pid = told.lines().last().unwrap().to_owned();
    drop(run);
    eventually("ended", || !is_alive(&pid)).await;
}

#[tokio::test]
async fn background_commands_are_checked_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let input = json!({ "command": "true", "background": true });
    let error = call(&all_runs(dir.path()), "shell", input).await;
    assert!(error.unwrap_err().to_string().contains("cannot run"));

    let run = one_run(dir.path());
    let secret = json!({ "command": "cat .env", "background": true });
    let shell = run.get("shell").unwrap();
    assert!(shell.validate_input(&secret).is_err());

    for _ in 0..8 {
        start(&run, "sleep 300").await;
    }
    let ninth = json!({ "command": "sleep 300", "background": true });
    let error = call(&run, "shell", ninth).await.unwrap_err();
    assert!(error.to_string().contains("stop one first"));
}

// spec: coding-harness.R-013
#[tokio::test]
async fn the_task_list_of_a_run_is_repeated_after_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let everyone = all_runs(dir.path());
    let run = everyone.for_run(RunId::new()).unwrap();
    assert!(run.after_compaction().is_empty());
    let tasks = json!({ "tasks": [
        { "title": "read the code", "status": "done" },
        { "title": "fix\nthe bug", "status": "in_progress" },
        { "title": "add a test", "status": "pending" },
    ] });
    let reply = call(&run, "task_list", tasks).await.unwrap();
    assert_eq!(reply, "saved; 2 of 3 open");
    let list = "<task-list>\n[x] read the code\n[>] fix the bug\n[ ] add a test\n</task-list>";
    assert_eq!(run.after_compaction(), [list]);
    // Another conversation at the same time has its own.
    let other = everyone.for_run(RunId::new()).unwrap();
    assert!(other.after_compaction().is_empty());
}

async fn write(run: &ToolRegistry, path: &str, content: &str) {
    let input = json!({ "path": path, "content": content });
    call(run, "write_file", input).await.unwrap();
}

async fn edit(run: &ToolRegistry, path: &str, old: &str, new: &str) {
    let input = json!({ "path": path, "old_string": old, "new_string": new });
    call(run, "edit_file", input).await.unwrap();
}

// spec: coding-harness.R-016
#[tokio::test]
async fn undo_takes_back_the_last_run_that_changed_files_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let read = |name: &str| std::fs::read_to_string(at(name)).unwrap();
    std::fs::write(at("a.txt"), "one").unwrap();
    std::fs::write(at("b.txt"), "b").unwrap();

    let first = one_run(dir.path());
    edit(&first, "a.txt", "one", "two").await;
    let second = one_run(dir.path());
    edit(&second, "a.txt", "two", "three").await;
    edit(&second, "./a.txt", "three", "four").await;
    write(&second, "b.txt", "B").await;
    write(&second, "new/c.txt", "c").await;
    edit(&second, "new/c.txt", "c", "C").await;
    // A run that changes nothing is not the last one that did.
    let _third = one_run(dir.path());

    let undone = undo(dir.path()).await.unwrap();
    assert_eq!(undone.restored, ["a.txt", "b.txt"]);
    assert_eq!(undone.removed, ["new/c.txt"]);
    assert_eq!(undone.left, []);
    assert_eq!((read("a.txt"), read("b.txt")), ("two".into(), "b".into()));
    assert!(!at("new/c.txt").exists());
    assert_eq!(undo(dir.path()).await.unwrap(), Undone::default());
}

// spec: coding-harness.R-016
#[tokio::test]
async fn edits_of_one_response_are_all_undone() {
    let dir = tempfile::tempdir().unwrap();
    let run = one_run(dir.path());
    let names: Vec<String> = (0..20).map(|n| format!("{n}.txt")).collect();
    futures::future::join_all(names.iter().map(|name| write(&run, name, "x"))).await;
    assert_eq!(undo(dir.path()).await.unwrap().removed.len(), 20);
}

// spec: coding-harness.R-017
#[tokio::test]
async fn a_file_changed_since_is_left_alone_and_named() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    for name in ["gone.txt", "same.txt"] {
        std::fs::write(at(name), "at first").unwrap();
    }
    let run = one_run(dir.path());
    for name in [
        "new.txt",
        "new-gone.txt",
        "gone.txt",
        "same.txt",
        "mine.txt",
    ] {
        write(&run, name, "by the run").await;
    }
    std::fs::write(at("mine.txt"), "by a person").unwrap();
    std::fs::remove_file(at("gone.txt")).unwrap();
    // The person took these two back already.
    std::fs::remove_file(at("new-gone.txt")).unwrap();
    std::fs::write(at("same.txt"), "at first").unwrap();
    let ignored = std::fs::read_to_string(at(".agentos/undo/.gitignore"));
    assert_eq!(ignored.unwrap(), "*\n", "no copies in a commit");

    let undone = undo(dir.path()).await.unwrap();
    assert_eq!(undone.removed, ["new-gone.txt", "new.txt"]);
    assert_eq!(undone.restored, ["same.txt"]);
    let left = [("gone.txt", "deleted since"), ("mine.txt", "changed since")];
    assert_eq!(undone.left, left.map(|(a, b)| (a.into(), b.into())));
    let mine = std::fs::read_to_string(at("mine.txt")).unwrap();
    assert_eq!(mine, "by a person");
}

#[tokio::test]
async fn undo_does_not_leave_the_workspace_and_its_log_is_closed_to_the_agent() {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("project");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(outer.path().join("outside.txt"), "x").unwrap();
    let run = one_run(&root);
    write(&run, "a.txt", "x").await;

    let log = root.join(".agentos/undo");
    let entries = || std::fs::read_dir(&log).unwrap().flatten();
    let entry = entries().find(|e| e.path().extension().is_some());
    let entry = entry.unwrap().path();
    let name = format!(".agentos/undo/{}", entry.file_name().unwrap().display());
    let forge = json!({ "path": name, "content": "{}" });
    assert!(call(&run, "write_file", forge).await.is_err());

    let forged = std::fs::read_to_string(&entry).unwrap();
    std::fs::write(&entry, forged.replace("a.txt", "../outside.txt")).unwrap();
    let undone = undo(&root).await.unwrap();
    assert_eq!(undone.left.len(), 1);
    assert!(outer.path().join("outside.txt").exists());
}
