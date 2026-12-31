//! Plan mode in a session of `agentos acp` (`specs/plan-mode.md`).

#[allow(dead_code)]
#[path = "acp/editor.rs"]
mod editor;

use std::collections::VecDeque;

use serde_json::{Value, json};

use editor::{Editor, Home, Step, abilities};

const SPEC: &str = "# Discount\n\n## Requirements\n\n- R-001: The discount is read.\n\
    - R-002: It is taken off.\n\n## Tasks\n\n- [ ] T-001: Read it. (R-001)\n\
    - [ ] T-002: Take it off. (R-002)\n";

fn say(text: &str) -> Step {
    Step::Text(text.into())
}

fn call(tool: &str, input: Value) -> Step {
    Step::Calls(vec![(tool.into(), input)])
}

fn write(path: &str, text: &str) -> Step {
    call("write_file", json!({ "path": path, "content": text }))
}

fn hand_in() -> Step {
    call("hand_in_plan", json!({ "spec": "specs/discount.md" }))
}

fn finish(task: &str) -> Step {
    call("finish_task", json!({ "task": task }))
}

/// A session in plan mode, with a person who chooses `choices` in turn and
/// allows every other call.
async fn plan(home: &Home, choices: &[&'static str]) -> (Editor, String) {
    let mut choices: VecDeque<_> = choices.iter().copied().collect();
    let mut editor = home.editor();
    editor.answers = Box::new(move |_, params| {
        let is_question = params["toolCall"]["kind"] == "switch_mode";
        let chosen = match is_question {
            true => choices.pop_front().expect("a question that nobody expects"),
            false => "allow",
        };
        Some(Ok(json!({
            "outcome": { "outcome": "selected", "optionId": chosen },
        })))
    });
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    mode(&mut editor, &session, "plan").await;
    (editor, session)
}

async fn mode(editor: &mut Editor, session: &str, id: &str) {
    let set = json!({ "sessionId": session, "modeId": id });
    editor.request("session/set_mode", set).await;
    editor.take();
}

fn spec(home: &Home) -> String {
    std::fs::read_to_string(home.project().join("specs/discount.md")).unwrap()
}

/// Puts a program on the path of the agent.
fn program(home: &Home, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let file = home.folder("bin").join(name);
    std::fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// How many tasks each list says are done.
fn done(updates: &[Value]) -> Vec<usize> {
    let lists = updates
        .iter()
        .filter(|update| update["sessionUpdate"] == "plan_update");
    let done = |list: &Value| {
        let entries = list["plan"]["entries"].as_array().unwrap();
        entries
            .iter()
            .filter(|e| e["status"] == "completed")
            .count()
    };
    lists.map(done).collect()
}

// spec: plan-mode.R-001
// spec: plan-mode.R-003
// spec: plan-mode.R-004
// spec: plan-mode.R-005
// spec: plan-mode.R-006
// spec: plan-mode.R-007
// spec: plan-mode.R-008
// spec: plan-mode.R-010
// spec: plan-mode.ST-001
// spec: plan-mode.ST-003
// spec: plan-mode.ST-004
// spec: plan-mode.ST-005
#[tokio::test]
async fn a_plan_is_written_approved_and_worked_off() {
    let ticked = SPEC.replace("- [ ] T-002", "- [x] T-002");
    let home = Home::new([
        write("code.txt", "too early"),
        finish("T-001"),
        write("specs/discount.md", "# Discount\n- R-001: x\n"),
        hand_in(),
        write("specs/discount.md", SPEC),
        hand_in(),
        // Now it works, first without the change that the check wants.
        finish("T-002"),
        finish("T-001"),
        write("code.txt", "ok"),
        write("specs/discount.md", &ticked),
        finish("T-001"),
        finish("T-002"),
        say("built"),
    ])
    .await;
    home.configure(json!({ "agent": { "finishCheck": "test -f code.txt" } }));
    let (mut editor, session) = plan(&home, &["accept_edits"]).await;
    editor.prompt(&session, "add a discount").await;

    let asked = editor.asked("session/request_permission");
    let cards: Vec<_> = asked
        .iter()
        .filter(|a| a["toolCall"]["kind"] == "switch_mode")
        .collect();
    assert_eq!(cards.len(), 1);
    let card = cards[0]["toolCall"].to_string();
    assert!(card.contains("R-002: It is taken off.") && card.contains("2 requirements, 2 tasks"));
    assert!(card.contains("test -f code.txt"));
    let ways: Vec<_> = cards[0]["options"].as_array().unwrap().iter().collect();
    let ways: Vec<_> = ways.iter().map(|way| &way["optionId"]).collect();
    assert_eq!(ways, ["default", "accept_edits", "auto", "change"]);
    // The person approved the check with the plan, and edits with the mode.
    assert_eq!(asked.len(), 1, "{asked:?}");

    let said = home.model.all_requests();
    for text in [
        // The change and the check from before the approval.
        "denied by permission policy",
        "R-001 has no task",
        "there is no task",
        "The person approved specs/discount.md",
        "T-001 comes before T-002",
        "T-001 is not done yet",
        "T-001 is done and ticked",
        "Every task is done",
    ] {
        assert!(said.contains(text), "{text}");
    }
    let updates = editor.take();
    let modes = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "current_mode_update");
    let modes: Vec<_> = modes.map(|u| &u["currentModeId"]).collect();
    assert_eq!(modes, ["accept_edits"]);
    // The tick of the model itself was taken back.
    assert_eq!(done(&updates), [0, 0, 1, 2]);
    let notices = updates.iter().filter(|u| u["sessionUpdate"] == "notice");
    let notices: Vec<_> = notices.map(|u| &u["title"]).collect();
    assert_eq!(notices, ["T-002 is open again"]);
    assert_eq!(spec(&home).matches("- [x]").count(), 2);
    editor.close().await;
}

// spec: plan-mode.ST-002
// spec: plan-mode.R-011
// spec: plan-mode.R-012
#[tokio::test]
async fn a_plan_is_changed_and_goes_on_in_another_session() {
    let home = Home::new([
        write("specs/discount.md", SPEC),
        hand_in(),
        say("what should change?"),
        hand_in(),
        finish("T-001"),
        say("one is done"),
        say("I read it"),
    ])
    .await;
    // Without SpecOS and a check the person says when a task is done.
    let (mut editor, session) = plan(&home, &["change", "default", "done"]).await;
    editor.prompt(&session, "add a discount").await;
    assert!(home.model.last_request().contains("wants changes"));
    assert!(!home.model.last_request().contains("Plan mode is off"));
    editor.prompt(&session, "nothing, go").await;
    assert!(spec(&home).contains("- [x] T-001"));
    editor.close().await;

    // The person ticks one task and changes what the other stands for.
    let file = home.project().join("specs/discount.md");
    let text = spec(&home)
        .replace("- [ ] T-002", "- [x] T-002")
        .replace("The discount is read.", "It is read once.");
    std::fs::write(&file, text).unwrap();
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "where are we?").await;
    let asked = home.model.last_request();
    assert!(
        asked.contains("1 of 2 tasks are done, next is T-001"),
        "{asked}"
    );
    assert!(spec(&home).contains("- [ ] T-001") && spec(&home).contains("- [x] T-002"));
    editor.close().await;
}

// spec: plan-mode.R-003
// spec: plan-mode.R-009
#[tokio::test]
async fn with_specos_a_task_needs_a_passing_test() {
    let home = Home::new([
        write("specs/discount.md", SPEC),
        hand_in(),
        call("shell", json!({ "command": "touch linted" })),
        hand_in(),
        finish("T-001"),
        write("tested", "x"),
        finish("T-001"),
        say("one is done"),
    ])
    .await;
    let report = |status: &str| {
        let requirements = json!([{ "id": "R-001", "status": status, "tests": [] }]);
        json!({ "specs": [{ "path": "specs/discount.md", "requirements": requirements }] })
    };
    program(
        &home,
        "specos",
        &format!(
            "case $1 in\n\
             lint) test -f ../lint-ok && exit 0; touch ../lint-ok; echo 'R-002 is vague'; exit 1 ;;\n\
             check) if test -f tested; then echo '{}'; else echo '{}'; exit 1; fi ;;\n\
             esac",
            report("pass"),
            report("no_test"),
        ),
    );
    let (mut editor, session) = plan(&home, &["accept_edits"]).await;
    editor.prompt(&session, "add a discount").await;
    let said = home.model.all_requests();
    for text in [
        "R-002 is vague",
        "R-001 has no test",
        "spec: discount.R-001",
        "T-001 is done and ticked",
    ] {
        assert!(said.contains(text), "{text}");
    }
    assert!(spec(&home).contains("- [x] T-001"));
    editor.close().await;
}
