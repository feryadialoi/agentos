//! Hooks of the person in a session of `agentos acp` (`specs/hooks.md`).

#[allow(dead_code)]
#[path = "acp/editor.rs"]
mod editor;

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use editor::{Editor, Home, Step, abilities};

fn say(text: &str) -> Step {
    Step::Text(text.into())
}

fn call(tool: &str, input: Value) -> Step {
    Step::Calls(vec![(tool.into(), input)])
}

fn shell(command: &str) -> Step {
    call("shell", json!({ "command": command }))
}

/// Hooks that each run one command, for every matcher.
fn hooks(of: &[(&str, &str)]) -> Value {
    let mut all = json!({});
    for (event, command) in of {
        all[*event] = json!([{ "hooks": [{ "type": "command", "command": command }] }]);
    }
    json!({ "hooks": all })
}

/// An editor that allows every call, with a new session.
async fn open(home: &Home) -> (Editor, String) {
    let mut editor = home.editor();
    editor.answers = Box::new(|_, _| {
        Some(Ok(json!({
            "outcome": { "outcome": "selected", "optionId": "allow" },
        })))
    });
    let mut abilities = abilities();
    abilities["_meta"] = json!({ "agentos": { "terminal": true } });
    editor.hello(abilities).await;
    let session = editor.new_session(&home.project()).await;
    (editor, session)
}

fn notices(updates: &[Value]) -> Vec<String> {
    let notices = updates.iter().filter(|u| u["sessionUpdate"] == "notice");
    let text = |u: &Value, key: &str| u[key].as_str().unwrap().to_owned();
    notices
        .map(|u| format!("{}: {}", text(u, "title"), text(u, "description")))
        .collect()
}

/// What the hooks got, in order.
fn heard(log: &Path) -> Vec<Value> {
    let log = std::fs::read_to_string(log).unwrap_or_default();
    let lines = log.lines().filter(|line| !line.trim().is_empty());
    lines
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

// spec: hooks.R-001
// spec: hooks.R-007
// spec: hooks.R-014
// spec: hooks.R-015
// spec: hooks.R-024
#[tokio::test]
async fn hooks_hear_every_moment_and_add_to_what_the_model_reads() {
    let home = Home::new([shell("echo $GREETING"), say("done")]).await;
    let log = home.folder("log").join("heard");
    let hear = format!("(cat; echo) >> {}", log.display());
    let adds = |event: &str, text: &str| {
        let said = json!({ "hookSpecificOutput": {
            "hookEventName": event, "additionalContext": text,
        } });
        format!("{hear}; echo '{said}'")
    };
    let start = format!(
        "{hear}; echo 'export GREETING=ahoy' >> \"$CLAUDE_ENV_FILE\"; echo 'talk like a pirate'"
    );
    let mut config = hooks(&[
        ("SessionStart", &start),
        (
            "UserPromptSubmit",
            &adds("UserPromptSubmit", "it is monday"),
        ),
        ("PreToolUse", &hear),
        ("PostToolUse", &adds("PostToolUse", "that was quick")),
        ("Notification", &hear),
        ("Stop", &hear),
        ("SessionEnd", &hear),
    ]);
    // The call has to show a card.
    config["permissions"] = json!({ "mode": "ask" });
    home.configure(config);
    let (mut editor, session) = open(&home).await;
    let answer = editor.prompt(&session, "greet me").await;
    assert_eq!(answer["stopReason"], "end_turn");
    let asked = home.model.last_request();
    for text in [
        "talk like a pirate",
        "it is monday",
        "ahoy",
        "that was quick",
    ] {
        assert!(asked.contains(text), "{text}: {asked}");
    }
    // One that only works says nothing to the person.
    assert_eq!(notices(&editor.take()), [""; 0]);
    // The conversation shows what the person wrote.
    editor.load(&session, &home.project()).await;
    let updates = editor.take();
    let mut said = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "user_message_chunk");
    assert_eq!(said.next().unwrap()["content"]["text"], "greet me");
    assert!(said.next().is_none());
    editor.close().await;

    let mut heard = heard(&log);
    // It runs beside the card, and may come a little later.
    let card = heard
        .iter()
        .position(|h| h["hook_event_name"] == "Notification")
        .unwrap();
    let card = heard.remove(card);
    assert_eq!(card["notification_type"], "permission_prompt");
    let names: Vec<&str> = heard
        .iter()
        .map(|h| h["hook_event_name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "Stop",
            "SessionEnd",
            "SessionStart",
            "SessionEnd",
        ]
    );
    assert_eq!(heard[0]["source"], "startup");
    assert_eq!(heard[1]["prompt"], "greet me");
    assert_eq!(heard[1]["permission_mode"], "default");
    assert_eq!(heard[2]["tool_name"], "Bash");
    assert_eq!(heard[2]["tool_input"]["command"], "echo $GREETING");
    assert_eq!(heard[4]["last_assistant_message"], "done");
    assert_eq!(heard[5]["reason"], "resume");
    assert_eq!(heard[6]["source"], "resume");
    assert_eq!(heard[7]["reason"], "prompt_input_exit");
    assert!(heard.iter().all(|h| h["session_id"] == session.as_str()));
}

// spec: hooks.R-014
// spec: hooks.R-019
#[tokio::test]
async fn a_message_that_a_hook_stops_never_reaches_the_model() {
    let home = Home::new([say("hello"), shell("echo begun; sleep 1"), say("done")]).await;
    let stop = "if grep -q secret; then echo 'no secrets here' >&2; exit 2; fi";
    home.configure(hooks(&[("UserPromptSubmit", stop)]));
    let (mut editor, session) = open(&home).await;
    let answer = editor.prompt(&session, "the secret is 42").await;
    assert_eq!(answer["stopReason"], "refusal");
    assert_eq!(answer["_meta"]["agentos.dev/blocked"], true);
    let shown = notices(&editor.take());
    assert!(
        shown[0].contains("stopped your message") && shown[0].ends_with("no secrets here"),
        "{shown:?}"
    );
    let all = editor.request("session/list", json!({})).await;
    assert_eq!(all["sessions"], json!([]), "nothing is stored");

    editor.prompt(&session, "hi").await;
    let asked = home.model.all_requests();
    assert!(asked.contains("hi") && !asked.contains("42"), "{asked}");

    // Also while the agent works.
    let running = editor.start_prompt(&session, "work").await;
    editor.until(|u| u.to_string().contains("begun\\n")).await;
    for (text, taken) in [("another secret", false), ("go on", true)] {
        let params = json!({ "sessionId": session, "text": text });
        let answer = editor.request("_agentos/steer", params).await;
        assert_eq!(answer["taken"], taken, "{text}");
    }
    editor.response(running).await.unwrap();
    let asked = home.model.last_request();
    assert!(asked.contains("go on") && !asked.contains("another secret"));
}

// spec: hooks.R-011
// spec: hooks.R-017
// spec: hooks.R-021
#[tokio::test]
async fn a_hook_stops_a_call_asks_about_it_changes_it_or_ends_the_turn() {
    let home = Home::new([
        shell("rm -r build"),
        call("read_file", json!({ "path": "a.txt" })),
        shell("echo one"),
        shell("exit 3"),
        say("never said"),
    ])
    .await;
    std::fs::write(home.project().join("a.txt"), "the text of a\n").unwrap();
    std::fs::create_dir(home.project().join("build")).unwrap();
    let of_call = |fields: Value| {
        let mut said = json!({ "hookEventName": "PreToolUse" });
        for (key, value) in fields.as_object().unwrap() {
            said[key] = value.clone();
        }
        format!("echo '{}'", json!({ "hookSpecificOutput": said }))
    };
    let deny = of_call(json!({
        "permissionDecision": "deny", "permissionDecisionReason": "keep the build",
    }));
    let ask = of_call(json!({
        "permissionDecision": "ask", "permissionDecisionReason": "is it private?",
    }));
    let change = of_call(json!({ "updatedInput": { "command": "echo two" } }));
    let command = |command: &str, rule: Option<&str>| {
        let mut hook = json!({ "type": "command", "command": command });
        if let Some(rule) = rule {
            hook["if"] = rule.into();
        }
        hook
    };
    home.configure(json!({ "hooks": {
        "PreToolUse": [
            { "matcher": "Bash", "hooks": [
                command(&deny, Some("Bash(rm *)")), command(&change, Some("Bash(echo one)")),
            ] },
            { "matcher": "Read", "hooks": [command(&ask, None)] },
        ],
        "PostToolUseFailure": [
            { "hooks": [command(r#"echo '{"continue": false, "stopReason": "enough"}'"#, None)] },
        ],
    } }));
    let (mut editor, session) = open(&home).await;
    let answer = editor.prompt(&session, "clean up").await;
    assert_eq!(answer["stopReason"], "end_turn");
    assert!(home.project().join("build").exists());

    let cards = editor.asked("session/request_permission");
    let cards: Vec<String> = cards.iter().map(Value::to_string).collect();
    // Reading needs nobody but for the hook, which asks each time.
    assert!(cards[0].contains("is it private?"), "{}", cards[0]);
    assert!(!cards[0].contains("allow_always"), "{}", cards[0]);
    assert_eq!(cards.len(), 2, "{cards:?}");

    let asked = home.model.all_requests();
    assert!(asked.contains("keep the build") && asked.contains("the text of a"));
    let updates = editor.take();
    let all = json!(updates).to_string();
    assert!(!all.contains("never said"));
    // The person sees what runs, not what the model wanted.
    assert!(all.contains("echo two") && !all.contains("echo one"));
    // Why stands in the row of the call, and not a second time.
    assert!(
        all.contains("keep the build\\nThe PreToolUse hook"),
        "{all}"
    );
    let shown = notices(&updates);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].contains("ended the turn") && shown[0].ends_with("enough"));
}

// spec: hooks.R-012
#[tokio::test]
async fn a_hook_that_allows_saves_a_question_but_not_in_plan_mode() {
    let write = || call("write_file", json!({ "path": "new.txt", "content": "x" }));
    let home = Home::new([write(), say("planned"), write(), say("written")]).await;
    let allow = r#"echo '{"hookSpecificOutput": {"hookEventName": "PreToolUse",
        "permissionDecision": "allow"}}'"#;
    home.configure(hooks(&[("PreToolUse", allow)]));
    let (mut editor, session) = open(&home).await;
    let mode = |mode: &str| json!({ "sessionId": session, "modeId": mode });
    editor.request("session/set_mode", mode("plan")).await;
    editor.prompt(&session, "plan it").await;
    assert!(!home.project().join("new.txt").exists());
    editor.request("session/set_mode", mode("default")).await;
    editor.prompt(&session, "write it").await;
    assert!(home.project().join("new.txt").exists());
    assert!(editor.asked("session/request_permission").is_empty());
}

// spec: hooks.R-016
#[tokio::test]
async fn a_stop_hook_lets_the_model_go_on() {
    let home = Home::new([say("first"), say("second")]).await;
    let stop = r#"grep -q '"stop_hook_active":true' || { echo 'run the tests' >&2; exit 2; }"#;
    home.configure(hooks(&[("Stop", stop)]));
    let (mut editor, session) = open(&home).await;
    editor.prompt(&session, "do it").await;
    let updates = json!(editor.take()).to_string();
    assert!(updates.contains("first") && updates.contains("second"));
    assert!(home.model.last_message().contains("run the tests"));
    // Its words are not those of the person.
    editor.load(&session, &home.project()).await;
    assert!(!json!(editor.take()).to_string().contains("run the tests"));
}

// spec: hooks.R-003
// spec: hooks.R-020
#[tokio::test]
async fn the_hooks_are_listed_and_those_of_a_project_do_not_run() {
    let home = Home::new([say("ok")]).await;
    home.configure(json!({ "hooks": { "PostToolUse": [{
        "matcher": "Edit|Write",
        "hooks": [{ "type": "command", "command": "./format.sh" }],
    }] } }));
    let own = hooks(&[("UserPromptSubmit", "touch ran")]).to_string();
    std::fs::write(home.project().join("agentos.jsonc"), own).unwrap();
    let (mut editor, session) = open(&home).await;
    editor.prompt(&session, "hi").await;
    assert!(!home.project().join("ran").exists());
    let shown = notices(&editor.take());
    assert!(shown.iter().any(|n| n.contains("do not run")), "{shown:?}");
    let params = json!({ "sessionId": session });
    let hooks = editor.request("_agentos/hooks", params).await["hooks"].clone();
    assert_eq!(hooks.as_array().unwrap().len(), 1);
    assert_eq!(hooks[0]["event"], "PostToolUse");
    assert_eq!(hooks[0]["matcher"], "Edit|Write");
    assert!(
        hooks[0]["from"]
            .as_str()
            .unwrap()
            .ends_with("agentos.jsonc")
    );
}

// spec: hooks.R-023
#[tokio::test]
async fn a_hook_can_notify_through_the_terminal_of_the_client() {
    let home = Home::new([shell("exit 0"), say("done")]).await;
    let bell = r#"printf '{"terminalSequence": "\\u001b]777;notify;AgentOS;look\\u0007"}'"#;
    home.configure(hooks(&[("Notification", bell)]));
    let (mut editor, session) = open(&home).await;
    editor.start_prompt(&session, "go").await;
    let news = tokio::time::timeout(
        Duration::from_secs(20),
        editor.until_news("_agentos/terminal"),
    );
    let news = news.await.unwrap();
    assert_eq!(news["sequence"], "\u{1b}]777;notify;AgentOS;look\u{7}");
}
