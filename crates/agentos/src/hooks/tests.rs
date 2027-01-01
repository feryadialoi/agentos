use super::*;
use std::time::Instant;

fn set(config: Value) -> HookSet {
    HookSet::read(&serde_json::from_value(config).expect("a configuration"))
}

fn session(set: HookSet, folder: &Path) -> Arc<OfSession> {
    let session = Session {
        id: "s-1".into(),
        folder: folder.to_path_buf(),
        model: "mock/one".into(),
        servers: vec!["memory".into()],
        mode: Box::new(|| "acceptEdits"),
    };
    OfSession::new(Arc::new(set), session).expect("hooks")
}

/// One event with one matcher.
fn hooks(event: &str, matcher: &str, commands: &[&str]) -> HookSet {
    let entry = |command: &&str| json!({ "type": "command", "command": command });
    let entries: Vec<Value> = commands.iter().map(entry).collect();
    set(json!({ "hooks": { event: [{ "matcher": matcher, "hooks": entries }] } }))
}

fn before(tool: &str, input: Value) -> HookEvent {
    HookEvent::PreToolUse(HookedCall {
        id: "c-1".into(),
        tool: tool.into(),
        input,
    })
}

// spec: hooks.R-001
// spec: hooks.R-002
// spec: hooks.R-004
#[test]
fn what_agentos_does_not_have_is_named_and_does_not_run() {
    let config = json!({
        "PreToolUse": [{ "hooks": [
            { "type": "command", "command": "a", "timeout": 5, "statusMessage": "x" },
            { "type": "http", "url": "https://example.com" },
            { "type": "command", "command": "b", "if": "WebSearch(x)" },
        ]}],
        "PreCompact": [{ "hooks": [{ "type": "command", "command": "c" }] }],
        "SessionStart": [{ "matcher": "startup", "hooks": [
            { "type": "command", "command": "node", "args": ["d.js"] },
        ]}],
    });
    let read = set(json!({ "hooks": config }));
    let list = read.list();
    let shown: Vec<_> = list
        .iter()
        .map(|hook| {
            (
                hook.event.as_str(),
                hook.matcher.as_str(),
                hook.command.as_str(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("SessionStart", "startup", "node d.js"),
            ("PreToolUse", "", "a")
        ]
    );
    let warnings = read.warnings.join("\n");
    for named in ["PreCompact", "`http`", "WebSearch(x)"] {
        assert!(warnings.contains(named), "{named} in {warnings}");
    }
    assert!(set(json!({ "hooks": config, "disableAllHooks": true })).is_empty());
}

// spec: hooks.R-027
// spec: hooks.R-028
#[test]
fn hooks_of_the_session_run_beside_those_of_the_file_and_without_them() {
    let given = || {
        let groups = json!({
            "PermissionRequest": [{ "hooks": [{ "type": "command", "command": "ask-boss" }] }],
            "Elicitation": [{ "hooks": [{ "type": "command", "command": "x" }] }],
        });
        serde_json::from_value(groups).expect("groups")
    };
    let mut both = hooks("Stop", "", &["beep"]);
    both.add(given(), "--settings");
    let list = both.list();
    assert_eq!(list[0].command, "ask-boss");
    assert_eq!(list[0].from, "--settings");
    assert_eq!(list[1].command, "beep");
    assert!(both.warnings[0].contains("Elicitation"));

    let mut alone = set(json!({ "disableAllHooks": true }));
    alone.add(given(), "--settings");
    assert_eq!(alone.list().len(), 1);
    assert!(!alone.hidden.is_empty(), "no hook gets a key");
}

// spec: hooks.R-006
// spec: hooks.R-007
// spec: hooks.R-008
#[tokio::test]
async fn a_hook_reads_the_call_as_claude_code_tells_it() {
    let folder = tempfile::tempdir().unwrap();
    let hook = "cat > got.json; echo \"$CLAUDE_PROJECT_DIR\" > dir";
    for (matcher, tool) in [("Edit|Write", "write_file"), ("write_file", "write_file")] {
        let session = session(hooks("PreToolUse", matcher, &[hook]), folder.path());
        session
            .run(&before("read_file", json!({ "path": "a" })))
            .await;
        assert!(!folder.path().join("got.json").exists());
        session
            .run(&before(tool, json!({ "path": "a.rs", "content": "x" })))
            .await;
        let got = std::fs::read_to_string(folder.path().join("got.json")).unwrap();
        let got: Value = serde_json::from_str(&got).unwrap();
        assert_eq!(got["session_id"], "s-1");
        assert_eq!(got["hook_event_name"], "PreToolUse");
        assert_eq!(got["permission_mode"], "acceptEdits");
        assert_eq!(got["tool_name"], "Write");
        let path = folder.path().join("a.rs");
        assert_eq!(got["tool_input"]["file_path"], path.display().to_string());
        let dir = std::fs::read_to_string(folder.path().join("dir")).unwrap();
        assert_eq!(dir.trim(), folder.path().display().to_string());
        std::fs::remove_file(folder.path().join("got.json")).unwrap();
    }
    let session = session(
        hooks("PreToolUse", "mcp__memory__.*", &["exit 2"]),
        folder.path(),
    );
    let blocked = session.run(&before("mcp_memory_add", json!({}))).await;
    assert!(blocked.block.is_some());
}

// spec: hooks.R-009
#[tokio::test]
async fn hooks_run_side_by_side_and_each_command_once() {
    let folder = tempfile::tempdir().unwrap();
    let commands = [
        "sleep 1; echo x >> n",
        "sleep 1; echo x >> n",
        "sleep 1; true",
    ];
    let session = session(hooks("PreToolUse", "", &commands), folder.path());
    let started = Instant::now();
    session
        .run(&before("shell", json!({ "command": "ls" })))
        .await;
    assert!(started.elapsed() < Duration::from_millis(1900));
    assert_eq!(
        std::fs::read_to_string(folder.path().join("n")).unwrap(),
        "x\n"
    );
}

// spec: hooks.R-009
// spec: hooks.R-022
#[tokio::test]
async fn a_hook_that_takes_too_long_ends_with_all_it_started() {
    let folder = tempfile::tempdir().unwrap();
    for (on_failure, blocks) in [("continue", false), ("block", true)] {
        let set = set(json!({ "hooks": { "PreToolUse": [{ "hooks": [{
            "type": "command", "timeout": 0.2, "onFailure": on_failure,
            "command": "(sleep 1; touch late) & sleep 5",
        }] }] } }));
        let session = session(set, folder.path());
        let started = Instant::now();
        let outcome = session.run(&before("shell", json!({}))).await;
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(outcome.notes[0].text.contains("timed out"));
        assert_eq!(outcome.block.is_some(), blocks);
    }
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(!folder.path().join("late").exists());
}

#[tokio::test]
async fn a_hook_may_leave_something_running() {
    let folder = tempfile::tempdir().unwrap();
    let hook = "(sleep 0.5; touch left) >/dev/null 2>&1 & exit 0";
    let session = session(hooks("PreToolUse", "", &[hook]), folder.path());
    let started = Instant::now();
    let outcome = session.run(&before("shell", json!({}))).await;
    assert_eq!(outcome, HookOutcome::default());
    assert!(started.elapsed() < Duration::from_millis(450));
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(folder.path().join("left").exists());
}

// spec: hooks.R-013
#[tokio::test]
async fn the_strictest_hook_wins() {
    let folder = tempfile::tempdir().unwrap();
    let says = |decision: &str| {
        format!(r#"echo '{{"hookSpecificOutput":{{"permissionDecision":"{decision}"}}}}'"#)
    };
    let (allow, ask, deny) = (says("allow"), says("ask"), says("deny"));
    use agentos_core::permission::Decision;
    for (commands, wanted) in [
        (vec![allow.as_str()], Decision::Allow),
        (vec![&allow, &ask], Decision::Ask),
        (vec![&allow, &deny, &ask], Decision::Deny),
    ] {
        let session = session(hooks("PreToolUse", "", &commands), folder.path());
        let outcome = session.run(&before("shell", json!({}))).await;
        assert_eq!(outcome.decide(Decision::Ask), wanted);
    }
}

// spec: hooks.R-021
#[tokio::test]
async fn a_program_with_arguments_runs_without_a_shell() {
    let folder = tempfile::tempdir().unwrap();
    let set = set(
        json!({ "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{
        "type": "command", "if": "Bash(rm *)",
        "command": "touch", "args": ["${CLAUDE_PROJECT_DIR}/a b; c"],
    }] }] } }),
    );
    let session = session(set, folder.path());
    session
        .run(&before("shell", json!({ "command": "ls" })))
        .await;
    assert!(!folder.path().join("a b; c").exists());
    let call = before("shell", json!({ "command": "ls && rm x" }));
    session.run(&call).await;
    assert!(folder.path().join("a b; c").exists());
}

// spec: hooks.R-024
#[tokio::test]
async fn a_hook_leaves_variables_for_the_commands_of_the_agent() {
    let folder = tempfile::tempdir().unwrap();
    let hook = "echo 'export A=b' >> \"$CLAUDE_ENV_FILE\"; echo on main";
    let session = session(hooks("SessionStart", "startup", &[hook]), folder.path());
    assert_eq!(session.env_file(), None);
    let resumed = session.run(&HookEvent::SessionStart { source: "resume" });
    assert!(resumed.await.context.is_empty());
    let started = session.run(&HookEvent::SessionStart { source: "startup" });
    assert_eq!(started.await.context, ["on main"]);
    let file = session.env_file().expect("a file");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "export A=b\n");
    drop(session);
    assert!(!file.exists());
}

// spec: hooks.R-025
#[tokio::test]
async fn what_a_hook_in_the_background_says_comes_with_the_next_moment() {
    let folder = tempfile::tempdir().unwrap();
    let set = set(json!({ "hooks": { "PostToolUse": [{ "hooks": [{
        "type": "command", "async": true,
        "command": "sleep 0.3; echo '{\"systemMessage\":\"tests pass\"}'; exit 0",
    }] }] } }));
    let session = session(set, folder.path());
    let call = HookedCall {
        id: "c".into(),
        tool: "write_file".into(),
        input: json!({}),
    };
    let after = HookEvent::PostToolUse {
        call,
        result: "ok".into(),
        duration_ms: 1,
    };
    let started = Instant::now();
    assert_eq!(session.run(&after).await, HookOutcome::default());
    assert!(started.elapsed() < Duration::from_millis(250));
    tokio::time::sleep(Duration::from_millis(900)).await;
    let prompt = HookEvent::UserPromptSubmit {
        prompt: "hi".into(),
    };
    assert_eq!(session.run(&prompt).await.context, ["tests pass"]);
    assert!(session.run(&prompt).await.context.is_empty());
}
