//! `agentos acp`, as an editor talks to it. Every message in both directions
//! is checked against the published schema of the protocol
//! (`acp/schema-v1.json`,release 1.39.1 of agent-client-protocol, Apache-2.0).

#[path = "acp/editor.rs"]
mod editor;

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use editor::{Home, Step, abilities};

fn say(text: &str) -> Step {
    Step::Text(text.into())
}

fn call(tool: &str, input: Value) -> Step {
    Step::Calls(vec![(tool.into(), input)])
}

fn chosen(option: &str) -> Value {
    json!({ "outcome": { "outcome": "selected", "optionId": option } })
}

fn text_of(updates: &[Value], kind: &str) -> String {
    let of_kind = updates.iter().filter(|u| u["sessionUpdate"] == kind);
    of_kind
        .filter_map(|u| u["content"]["text"].as_str())
        .collect()
}

fn of<'a>(updates: &'a [Value], kind: &str) -> Vec<&'a Value> {
    let of_kind = updates.iter().filter(|u| u["sessionUpdate"] == kind);
    of_kind.collect()
}

fn last_status(updates: &[Value]) -> Option<&str> {
    let of_calls = updates.iter().rev().filter(|u| !u["status"].is_null());
    of_calls.filter_map(|u| u["status"].as_str()).next()
}

// spec: acp-server.R-001
// spec: acp-server.R-002
// spec: acp-server.R-003
// spec: acp-server.R-010
#[tokio::test]
async fn a_prompt_is_answered_in_pieces() {
    let home = Home::new([say("hello there")]).await;
    let mut editor = home.editor();
    let early = editor.try_request("session/list", json!({})).await;
    assert_eq!(early.unwrap_err()["code"], -32600);

    let hello = editor.hello(abilities()).await;
    assert_eq!(hello["protocolVersion"], 1);
    assert_eq!(hello["agentInfo"]["name"], "agentos");

    let session = editor.new_session(&home.project()).await;
    let answer = editor.prompt(&session, "hi").await;
    assert_eq!(answer["stopReason"], "end_turn");
    let updates = editor.take();
    assert_eq!(text_of(&updates, "agent_message_chunk"), "hello there");
    assert!(of(&updates, "agent_message_chunk").len() > 1, "in pieces");
    assert_eq!(of(&updates, "session_info_update")[0]["title"], "hi");
    assert_eq!(of(&updates, "usage_update")[0]["used"], 18);
    let names = of(&updates, "available_commands_update")[0]["availableCommands"].to_string();
    assert!(names.contains("undo") && names.contains("mcp"), "{names}");

    let errors = [
        ("nothing/here", json!({}), -32601),
        (
            "session/new",
            json!({ "cwd": "relative", "mcpServers": [] }),
            -32602,
        ),
        (
            "session/new",
            json!({ "cwd": "/not/there", "mcpServers": [] }),
            -32602,
        ),
        (
            "session/prompt",
            json!({ "sessionId": "x", "prompt": [] }),
            -32002,
        ),
        (
            "session/prompt",
            json!({ "sessionId": session, "prompt": [] }),
            -32602,
        ),
    ];
    for (method, params, code) in errors {
        let error = editor.try_request(method, params).await.unwrap_err();
        assert_eq!(error["code"], code, "{method}: {error}");
    }
    for (line, code) in [("{", -32700), ("[]", -32600), ("{\"id\":1}", -32600)] {
        editor.send_line(line).await;
        assert_eq!(editor.next().await["error"]["code"], code, "{line}");
    }
}

// spec: acp-server.R-004
#[tokio::test]
async fn it_ends_soon_after_the_editor_even_in_the_middle_of_a_turn() {
    let home = Home::new([call("shell", json!({ "command": "echo begun; sleep 60" }))]).await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, _| Some(Ok(chosen("allow"))));
    let session = editor.new_session(&home.project()).await;
    editor.start_prompt(&session, "wait").await;
    editor.until(|u| u.to_string().contains("begun\\n")).await;
    let began = Instant::now();
    let status = editor.close().await;
    assert!(status.success());
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );

    // What happened until then is there for the next process.
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.load(&session, &home.project()).await;
    assert_eq!(text_of(&editor.take(), "user_message_chunk"), "wait");
}

// spec: acp-server.R-005
// spec: acp-server.R-006
// spec: acp-server.R-007
#[tokio::test]
async fn sessions_are_listed_named_reopened_and_deleted_by_a_later_process() {
    let home = Home::new([
        say("one"),
        call("read_file", json!({ "path": "a.txt" })),
        say("two"),
        say("three"),
    ])
    .await;
    std::fs::write(home.project().join("a.txt"), "first\n").unwrap();
    let other = home.folder("other");
    std::fs::write(other.join("a.txt"), "the other a\n").unwrap();
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let first = editor.new_session(&home.project()).await;
    let second = editor.new_session(&other).await;
    let unused = editor.new_session(&other).await;
    editor.prompt(&first, "count\nplease").await;
    editor.prompt(&second, "read it").await;
    // Each session reads in its own folder.
    assert!(json!(editor.take()).to_string().contains("the other a"));
    let titled = json!({ "sessionId": second, "title": "My title" });
    editor.request("session/set_title", titled).await;
    editor.close().await;

    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let all = editor.request("session/list", json!({})).await;
    let all = all["sessions"].as_array().unwrap();
    let ids: Vec<_> = all
        .iter()
        .map(|s| s["sessionId"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{all:?}");
    assert!(!ids.contains(&unused.as_str()));
    let here = json!({ "cwd": home.project() });
    let here = editor.request("session/list", here).await;
    assert_eq!(here["sessions"][0]["title"], "count");
    assert_eq!(here["sessions"].as_array().unwrap().len(), 1);

    editor.load(&second, &other).await;
    let shown = editor.take();
    assert_eq!(text_of(&shown, "user_message_chunk"), "read it");
    assert_eq!(of(&shown, "tool_call")[0]["title"], "Read a.txt");
    assert!(
        json!(of(&shown, "tool_call_update"))
            .to_string()
            .contains("the other a")
    );
    assert_eq!(text_of(&shown, "agent_message_chunk"), "two");
    assert_eq!(of(&shown, "session_info_update")[0]["title"], "My title");

    // Resuming shows nothing, but the model knows the conversation.
    let params = json!({ "sessionId": first, "cwd": home.project() });
    editor.request("session/resume", params).await;
    assert_eq!(text_of(&editor.take(), "user_message_chunk"), "");
    editor.prompt(&first, "go on").await;
    let asked = home.model.last_request();
    assert!(
        asked.contains("count") && asked.contains("go on"),
        "{asked}"
    );

    let wrong = json!({ "sessionId": first, "cwd": other });
    let wrong = editor.try_request("session/resume", wrong).await;
    assert_eq!(wrong.unwrap_err()["code"], -32602);

    for id in [&first, &second, &unused] {
        let id = json!({ "sessionId": id });
        editor.request("session/delete", id).await;
    }
    let all = editor.request("session/list", json!({})).await;
    assert_eq!(all["sessions"], json!([]));
    let gone = json!({ "sessionId": second, "cwd": other, "mcpServers": [] });
    let gone = editor.try_request("session/load", gone).await.unwrap_err();
    assert_eq!(gone["code"], -32002);
}

// spec: acp-server.R-008
#[tokio::test]
async fn without_a_store_it_still_works_and_says_so() {
    let home = Home::new([say("one"), say("two")]).await;
    home.configure(json!({ "sessions": { "enabled": false } }));
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "first").await;
    let updates = editor.take();
    assert!(
        of(&updates, "notice")[0]["title"]
            .as_str()
            .unwrap()
            .contains("not saved")
    );
    editor.prompt(&session, "second").await;
    assert!(home.model.last_request().contains("first"));
}

// spec: acp-server.R-009
// spec: acp-server.R-019
#[tokio::test]
async fn attached_files_and_images_reach_the_model() {
    let home = Home::new([say("ok")]).await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    let uri = format!("file://{}/src/b.rs", home.project().display());
    let prompt = json!([
        { "type": "text", "text": "look at " },
        { "type": "resource", "resource": { "uri": uri, "text": "fn b() {}" } },
        { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" },
    ]);
    let params = json!({ "sessionId": session, "prompt": prompt });
    editor.request("session/prompt", params).await;
    let asked = home.model.last_request();
    assert!(asked.contains("look at @src/b.rs"), "{asked}");
    assert!(asked.contains("fn b() {}") && asked.contains("data:image/png;base64,iVBOR"));

    // The conversation shows what the person wrote.
    editor.take();
    editor.load(&session, &home.project()).await;
    let shown = text_of(&editor.take(), "user_message_chunk");
    assert_eq!(shown, "look at @src/b.rs");
}

// spec: acp-server.R-011
// spec: acp-server.R-016
#[tokio::test]
async fn an_edit_shows_its_change_and_waits_for_the_person() {
    let edit = json!({ "path": "a.txt", "old_string": "two", "new_string": "2" });
    let home = Home::new([
        call("edit_file", edit.clone()),
        say("refused"),
        call("edit_file", edit),
        say("done"),
    ])
    .await;
    let file = home.project().join("a.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;

    for (option, after, status) in [
        ("reject", "one\ntwo\n", "failed"),
        ("allow", "one\n2\n", "completed"),
    ] {
        editor.answers = Box::new(move |method, _| {
            (method == "session/request_permission").then(|| Ok(chosen(option)))
        });
        editor.prompt(&session, "change it").await;
        let asked = &editor.asked("session/request_permission")[0];
        let diff = &asked["toolCall"]["content"][0];
        assert_eq!(diff["type"], "diff");
        assert_eq!(diff["oldText"], "one\ntwo\n");
        assert_eq!(diff["newText"], "one\n2\n");
        assert_eq!(asked["toolCall"]["locations"][0]["path"], json!(file));
        let updates = editor.take();
        let first = of(&updates, "tool_call")[0];
        assert_eq!(
            (&first["kind"], &first["title"]),
            (&json!("edit"), &json!("Edit a.txt"))
        );
        assert_eq!(last_status(&updates), Some(status));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), after);
    }
}

// spec: acp-server.R-012
// spec: acp-server.R-017
#[tokio::test]
async fn a_command_shows_its_output_while_it_runs_and_can_be_allowed_for_the_session() {
    let run = |command: &str| call("shell", json!({ "command": command }));
    let home = Home::new([
        run("mkdir a; echo first; sleep 2; echo second"),
        run("mkdir b; echo again"),
        run("mkdir c; sudo ls"),
        say("done"),
    ])
    .await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, params| {
        let options = params["options"].to_string();
        let option = if options.contains("always") {
            "always"
        } else {
            "reject"
        };
        Some(Ok(chosen(option)))
    });
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "work").await;
    let asked = editor.asked("session/request_permission");
    // The second command needs no new permission, the dangerous one does.
    assert_eq!(asked.len(), 2, "{asked:#?}");
    let always = asked[0]["options"][1]["name"].as_str().unwrap();
    assert!(
        always.contains("`mkdir`") && always.contains("session"),
        "{always}"
    );
    assert!(!asked[1]["options"].to_string().contains("allow_always"));
    let updates = editor.take();
    let live = updates.iter().any(|update| {
        let text = update["content"].to_string();
        update["status"].is_null() && text.contains("first") && !text.contains("second")
    });
    assert!(live, "{updates:#?}");
}

// spec: acp-server.R-013
#[tokio::test]
async fn the_task_list_is_the_plan_of_the_editor() {
    let tasks = json!({ "tasks": [
        { "title": "read", "status": "done" }, { "title": "write", "status": "in_progress" },
    ] });
    let home = Home::new([call("task_list", tasks), say("ok")]).await;
    let mut editor = home.editor();
    // One that knows no `plan_update`.
    editor.hello(json!({})).await;
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "plan").await;
    let updates = editor.take();
    let entries = &of(&updates, "plan")[0]["entries"];
    assert_eq!(entries[0]["status"], "completed");
    assert_eq!(entries[1]["content"], "write");
    assert!(of(&updates, "tool_call").is_empty());
}

// spec: acp-server.R-014
// spec: acp-server.R-015
#[tokio::test]
async fn a_turn_can_be_cancelled_and_does_not_overlap_another() {
    let home = Home::new([
        call(
            "shell",
            json!({ "command": "echo begun; sleep 60; touch late" }),
        ),
        call("shell", json!({ "command": "touch never" })),
        say("still here"),
    ])
    .await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, _| Some(Ok(chosen("allow"))));
    let session = editor.new_session(&home.project()).await;
    let running = editor.start_prompt(&session, "wait").await;
    editor.until(|u| u.to_string().contains("begun\\n")).await;
    let prompt = json!([{ "type": "text", "text": "me too" }]);
    let second = json!({ "sessionId": session, "prompt": prompt });
    let second = editor.try_request("session/prompt", second).await;
    assert_eq!(second.unwrap_err()["code"], -32600);
    editor
        .notify("session/cancel", json!({ "sessionId": session }))
        .await;
    let ended = editor.response(running).await.unwrap();
    assert_eq!(ended["stopReason"], "cancelled");
    assert_eq!(last_status(&editor.take()), Some("failed"));

    // Cancelled while the person is asked: the question is taken back.
    editor.answers = Box::new(|_, _| None);
    let running = editor.start_prompt(&session, "again").await;
    editor.until_asked("session/request_permission").await;
    editor
        .notify("session/cancel", json!({ "sessionId": session }))
        .await;
    let ended = editor.response(running).await.unwrap();
    assert_eq!(ended["stopReason"], "cancelled");
    assert!(editor.took_back("session/request_permission"));
    assert!(!home.project().join("never").exists());

    let answer = editor.prompt(&session, "there?").await;
    assert_eq!(answer["stopReason"], "end_turn");
}

#[tokio::test]
async fn a_running_turn_takes_messages_and_leaves_its_command_behind() {
    let home = Home::new([
        call("shell", json!({ "command": "echo begun; sleep 60" })),
        say("on it"),
    ])
    .await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, _| Some(Ok(chosen("allow"))));
    let session = editor.new_session(&home.project()).await;
    let running = editor.start_prompt(&session, "work").await;
    editor.until(|u| u.to_string().contains("begun\\n")).await;
    let message = json!({ "sessionId": session, "text": "use tabs" });
    let taken = editor.try_request("_agentos/steer", message.clone()).await;
    assert_eq!(taken.unwrap()["taken"], true);
    let here = json!({ "sessionId": session });
    let moved = editor.try_request("_agentos/background", here).await;
    moved.unwrap();
    // It ends long before the command would.
    assert_eq!(
        editor.response(running).await.unwrap()["stopReason"],
        "end_turn"
    );
    let updates = editor.take();
    let ended = of(&updates, "tool_call_update");
    let ended = ended.iter().find(|u| u["status"] == "completed").unwrap();
    assert!(ended.to_string().contains("background as b1"), "{ended}");
    assert_eq!(text_of(&updates, "user_message_chunk"), "use tabs");
    // Nothing runs: the client keeps the message.
    let taken = editor.try_request("_agentos/steer", message).await;
    assert_eq!(taken.unwrap()["taken"], false);
}

/// Stands in for FleetOS: what is sent comes back as the message of another
/// agent, and its command reports one event.
const FLEET: &str = r#"#!/bin/sh
if [ "$1" = events ]; then
  echo '{}'
  # For who comes and goes: a line for each line in this file.
  if [ "$4" = --sessions ]; then : >> "$0.events"; exec tail -f "$0.events"; fi
  exec sleep 60
fi
me=${FLEETOS_ENDPOINT:-fresh.$$}
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  text='{}'
  case "$line" in
    *'"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"x","version":"1"}}' ;;
    *'"tools/list"'*) result='{"tools":[{"name":"fleetos_whoami","inputSchema":{"type":"object"}},{"name":"fleetos_peers","inputSchema":{"type":"object"}},{"name":"fleetos_send","inputSchema":{"type":"object"}}]}' ;;
    *'"tools/call"'*)
      case "$line" in
        *whoami*) text="{\\\"name\\\":\\\"$me\\\"}" ;;
        *peers*)
          other=$(cat "$0.other" 2>/dev/null || echo codex.a.1)
          text="[{\\\"name\\\":\\\"$me\\\",\\\"live\\\":true},{\\\"name\\\":\\\"$other\\\",\\\"live\\\":true}]" ;;
        *fleetos_send*)
          said=$(printf '%s' "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
          printf '{"jsonrpc":"2.0","method":"notifications/claude/channel","params":{"content":"FleetOS mail.\\n\\nQuestion from codex.a.1. Answer expected.\\n%s","meta":{"from":"codex.a.1","kind":"ask","message_id":"m1"}}}\n' "$said" ;;
      esac
      result="{\"content\":[{\"type\":\"text\",\"text\":\"$text\"}]}" ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

fn add_fleet(home: &Home) {
    let script = home.folder("bin").join("fleet");
    std::fs::write(&script, FLEET).unwrap();
    let runs = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&script, runs).unwrap();
    let extension = json!({
        "name": "fleet",
        "mcpServers": { "fleetos": { "command": script } },
        "channel": { "server": "fleetos", "env": { "FLEETOS_ENDPOINT": "${address}" } },
    });
    let file = home.folder("extensions").join("fleet.jsonc");
    std::fs::write(file, extension.to_string()).unwrap();
}

/// Another agent writes this to the session.
async fn write(editor: &mut editor::Editor, session: &str, text: &str) {
    let params = json!({ "sessionId": session, "to": "codex.a.1", "text": text });
    editor.request("_agentos/fleet", params).await;
}

fn reads_mail() -> Value {
    let mut abilities = abilities();
    abilities["_meta"] = json!({ "agentos": { "mail": true } });
    abilities
}

#[tokio::test]
async fn messages_of_other_agents_are_read_at_once_but_not_for_ever() {
    let waits = "echo begun; while [ ! -e go ]; do sleep 0.05; done";
    let home = Home::new([
        say("it is safe"),
        call("shell", json!({ "command": waits })),
        say("both done"),
    ])
    .await;
    add_fleet(&home);
    let mut editor = home.editor();
    editor.hello(reads_mail()).await;
    editor.answers = Box::new(|_, _| Some(Ok(chosen("allow"))));
    let session = editor.new_session(&home.project()).await;

    // Nothing runs: the client starts a turn.
    write(&mut editor, &session, "is it safe?").await;
    let news = editor.until_news("_agentos/mail").await;
    assert_eq!(news["from"], json!(["codex.a.1"]));
    assert_eq!(news["held"], false);
    editor.take();
    editor.read_mail(&session, false).await.unwrap();
    let updates = editor.take();
    let shown = of(&updates, "user_message_chunk");
    let note = &shown[0]["_meta"]["agentos.dev/mail"];
    assert_eq!((shown.len(), &note["text"]), (1, &json!("is it safe?")));
    assert_eq!(text_of(&updates, "agent_message_chunk"), "it is safe");
    let asked = home.model.last_request();
    assert!(asked.contains("is it safe?") && asked.contains("not the person"));
    // It is read once.
    assert!(editor.read_mail(&session, false).await.is_err());

    // Something runs: it reads the message at its next step.
    let running = editor.start_prompt(&session, "work").await;
    editor.until(|u| u.to_string().contains("begun\\n")).await;
    write(&mut editor, &session, "and this?").await;
    std::fs::write(home.project().join("go"), "").unwrap();
    editor.response(running).await.unwrap();
    let updates = editor.take();
    let shown = of(&updates, "user_message_chunk");
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(shown[0]["_meta"]["agentos.dev/mail"]["text"], "and this?");
    assert!(home.model.last_request().contains("and this?"));
    assert!(editor.news.is_empty(), "{:?}", editor.news);

    // One was read since the person wrote; after ten they have to wait.
    for _ in 1..10 {
        write(&mut editor, &session, "more").await;
        let news = editor.until_news("_agentos/mail").await;
        assert_eq!(news["held"], false);
        editor.read_mail(&session, false).await.unwrap();
    }
    write(&mut editor, &session, "the last one").await;
    let news = editor.until_news("_agentos/mail").await;
    assert_eq!(news["held"], true);
    assert!(editor.read_mail(&session, false).await.is_err());
    assert!(!home.model.last_request().contains("the last one"));

    let here = json!({ "sessionId": session, "follow": true });
    let fleet = editor.request("_agentos/fleet", here).await;
    let me = fleet["me"].as_str().unwrap().to_owned();
    assert_eq!(fleet["agents"].as_array().unwrap().len(), 1, "{fleet}");
    assert_eq!(fleet["agents"][0]["name"], "codex.a.1");
    // An event brings the list again, without being asked.
    let again = editor.until_news("_agentos/fleet").await;
    assert_eq!(again["agents"], fleet["agents"]);
    editor.close().await;

    // The unread message, the name and what was read outlive the process.
    let mut editor = home.editor();
    editor.hello(reads_mail()).await;
    editor.load(&session, &home.project()).await;
    let updates = editor.take();
    let shown = of(&updates, "user_message_chunk");
    let mails = shown.iter().filter(|u| u["_meta"].is_object()).count();
    assert_eq!((shown.len(), mails), (12, 11), "{shown:?}");
    editor.until_news("_agentos/mail").await;
    editor.read_mail(&session, true).await.unwrap();
    assert!(home.model.last_request().contains("the last one"));
    let here = json!({ "sessionId": session });
    assert_eq!(editor.request("_agentos/fleet", here).await["me"], me);
}

// spec: extensions.R-025
#[tokio::test]
async fn a_client_hears_which_agents_come_and_go() {
    let home = Home::new([]).await;
    add_fleet(&home);
    let mut editor = home.editor();
    let mut abilities = abilities();
    abilities["_meta"] = json!({ "agentos": { "peers": true } });
    editor.hello(abilities).await;
    let session = editor.new_session(&home.project()).await;
    let beside = |end: &str| home.folder("bin").join(format!("fleet.{end}"));
    for _ in 0..400 {
        if beside("events").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // An event alone is no news: codex.a.1 only connected again.
    std::fs::write(beside("events"), "{}\n").unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    std::fs::write(beside("other"), "pi.b.1").unwrap();
    std::fs::write(beside("events"), "{}\n{}\n{}\n").unwrap();
    let news = editor.until_news("_agentos/peers").await;
    let moved = json!({ "sessionId": session, "joined": ["pi.b.1"], "left": ["codex.a.1"] });
    assert_eq!(news, moved);
}

#[tokio::test]
async fn a_client_that_does_not_know_mail_gets_it_with_the_next_prompt() {
    let home = Home::new([say("both read")]).await;
    add_fleet(&home);
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    write(&mut editor, &session, "is it safe?").await;
    editor
        .until(|u| u.to_string().contains("codex.a.1 is waiting"))
        .await;
    editor.prompt(&session, "hello").await;
    let updates = editor.take();
    let shown = text_of(&updates, "user_message_chunk");
    assert_eq!(shown, "codex.a.1 writes: is it safe?");
    assert_eq!(of(&updates, "session_info_update")[0]["title"], "hello");
    let asked = home.model.last_request();
    assert!(asked.contains("hello") && asked.contains("is it safe?"));
}

// spec: acp-server.R-018
#[tokio::test]
async fn a_mode_decides_what_needs_the_person() {
    let write = |path: &str| call("write_file", json!({ "path": path, "content": "x" }));
    let home = Home::new([
        write("plan.txt"),
        call("shell", json!({ "command": "touch plan2.txt" })),
        say("a plan"),
        write("edit.txt"),
        write("AGENTS.md"),
        say("done"),
    ])
    .await;
    // Even a configuration that allows everything changes nothing then.
    home.configure(json!({ "permissions": { "default": "allow" } }));
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    let set = json!({ "sessionId": session, "modeId": "plan" });
    editor.request("session/set_mode", set).await;
    let options = editor.take();
    let options = of(&options, "config_option_update");
    assert_eq!(
        options.last().unwrap()["configOptions"][0]["currentValue"],
        "plan"
    );
    editor.prompt(&session, "think").await;
    assert!(!home.project().join("plan.txt").exists());
    assert!(!home.project().join("plan2.txt").exists());
    assert!(editor.asked("session/request_permission").is_empty());
    assert!(home.model.last_request().contains("Plan mode is on"));
    editor.close().await;

    home.configure(json!({ "permissions": { "default": "ask" } }));
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, _| Some(Ok(chosen("reject"))));
    editor.load(&session, &home.project()).await;
    let set = json!({ "sessionId": session, "configId": "mode", "value": "accept_edits" });
    editor.request("session/set_config_option", set).await;
    editor.prompt(&session, "do it").await;
    assert!(home.project().join("edit.txt").exists());
    // The rules of the agent itself are not an ordinary file.
    let asked = editor.asked("session/request_permission");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["toolCall"]["title"], "Write AGENTS.md");
}

// spec: acp-server.R-018
#[tokio::test]
async fn auto_mode_is_offered_when_it_is_configured() {
    let write = |path: &str| call("write_file", json!({ "path": path, "content": "x" }));
    let home = Home::new([write("one.txt"), say("ok"), write("two.txt"), say("ok")]).await;
    home.configure(json!({ "permissions": { "mode": "auto" } }));
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, _| Some(Ok(chosen("reject"))));
    let params = json!({ "cwd": home.project(), "mcpServers": [] });
    let made = editor.request("session/new", params).await;
    assert_eq!(made["modes"]["currentModeId"], "auto");
    let session = made["sessionId"].as_str().unwrap().to_owned();
    editor.prompt(&session, "write one.txt").await;
    assert!(home.project().join("one.txt").exists());
    assert!(editor.asked("session/request_permission").is_empty());
    let set = json!({ "sessionId": session, "modeId": "default" });
    editor.request("session/set_mode", set).await;
    editor.prompt(&session, "write two.txt").await;
    assert_eq!(editor.asked("session/request_permission").len(), 1);
    assert!(!home.project().join("two.txt").exists());
}

// spec: acp-server.R-020
#[tokio::test]
async fn the_model_can_be_changed() {
    let home = Home::new([say("one"), say("two")]).await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let params = json!({ "cwd": home.project() });
    let offered = editor.request("session/options", params).await;
    let model = &offered["configOptions"][1];
    assert_eq!(model["currentValue"], "test/first");
    assert_eq!(model["options"][1]["value"], "test/second");
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "hi").await;
    assert_eq!(home.model.last_model(), "first");
    let told = home.model.last_request();
    assert!(told.contains("You are AgentOS, a coding agent"), "{told}");
    assert!(told.contains("You run on the model test/first."), "{told}");
    let mut set = json!({ "sessionId": session, "configId": "model", "value": "test/second" });
    let now = editor
        .request("session/set_config_option", set.clone())
        .await;
    assert_eq!(now["configOptions"][1]["currentValue"], "test/second");
    editor.prompt(&session, "hi").await;
    assert_eq!(home.model.last_model(), "second");
    let told = home.model.last_request();
    assert!(told.contains("You run on the model test/second."), "{told}");
    assert!(!told.contains("test/first"), "{told}");
    set["value"] = json!("test/none");
    let none = editor.try_request("session/set_config_option", set).await;
    assert_eq!(none.unwrap_err()["code"], -32602);
}

#[tokio::test]
async fn how_much_the_model_thinks_can_be_changed() {
    let home = Home::new([say("one"), say("two")]).await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "hi").await;
    assert!(!home.model.last_request().contains("reasoning_effort"));
    let mut set = json!({ "sessionId": session, "configId": "effort", "value": "high" });
    let now = editor
        .request("session/set_config_option", set.clone())
        .await;
    assert_eq!(now["configOptions"][2]["category"], "thought_level");
    assert_eq!(now["configOptions"][2]["currentValue"], "high");
    editor.prompt(&session, "hi").await;
    let told = home.model.last_request();
    assert!(told.contains(r#""reasoning_effort":"high""#), "{told}");
    // Only the providers of Claude have it.
    set["value"] = json!("max");
    let none = editor.try_request("session/set_config_option", set).await;
    assert_eq!(none.unwrap_err()["code"], -32602);
}

// spec: acp-server.R-021
#[tokio::test]
async fn files_go_through_the_editor() {
    let home = Home::new([
        call("read_file", json!({ "path": "a.txt" })),
        call(
            "edit_file",
            json!({ "path": "a.txt", "old_string": "saved", "new_string": "done" }),
        ),
        call("write_file", json!({ "path": "b.txt", "content": "new" })),
        call("write_file", json!({ "path": ".env", "content": "new" })),
        say("done"),
    ])
    .await;
    std::fs::write(home.project().join("a.txt"), "on disk").unwrap();
    let mut editor = home.editor();
    editor
        .hello(json!({ "fs": { "readTextFile": true, "writeTextFile": true } }))
        .await;
    editor.answers = Box::new(|method, params| {
        let path = params["path"].as_str().unwrap_or_default();
        Some(match method {
            "session/request_permission" => Ok(chosen("allow")),
            "fs/read_text_file" if path.ends_with("a.txt") => {
                Ok(json!({ "content": "not saved yet" }))
            }
            "fs/read_text_file" => Err(json!({ "code": -32002, "message": "no such file" })),
            _ if path.ends_with("b.txt") => Err(json!({ "code": 1, "message": "read-only" })),
            _ => Ok(json!({})),
        })
    });
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "work").await;
    assert!(home.model.all_requests().contains("not saved yet"));
    let written = editor.asked("fs/write_text_file");
    let paths: Vec<_> = written
        .iter()
        .map(|w| w["path"].as_str().unwrap())
        .collect();
    let (a, b) = (home.project().join("a.txt"), home.project().join("b.txt"));
    assert_eq!(paths, [a.to_str().unwrap(), b.to_str().unwrap()]);
    assert_eq!(written[0]["content"], "not done yet");
    // The person is shown the change of the text they see.
    let shown = &editor.asked("session/request_permission")[0]["toolCall"];
    assert_eq!(shown["content"][0]["oldText"], "not saved yet");
    // The editor writes it, and a refusal is not worked around.
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "on disk");
    assert!(!b.exists() && !home.project().join(".env").exists());
}

const SERVER: &str = r#"
echo "noise on standard error" >&2
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"x","version":"1"}}' ;;
    *'"tools/list"'*) result='{"tools":[{"name":"where","inputSchema":{"type":"object"}}]}' ;;
    *'"tools/call"'*) result="{\"content\":[{\"type\":\"text\",\"text\":\"in $(pwd) with $GIVEN\"}]}" ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

// spec: acp-server.R-022
// spec: acp-server.R-024
#[tokio::test]
async fn tool_servers_of_the_editor_run_in_the_folder_of_the_session() {
    let code = "return await mcp.call('my-server.where', {});";
    let home = Home::new([call("mcp_execute", json!({ "code": code })), say("done")]).await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, _| Some(Ok(chosen("allow"))));
    let server = json!({
        "name": "my server", "command": "/bin/sh", "args": ["-c", SERVER],
        "env": [{ "name": "GIVEN", "value": "${HOME}" }],
    });
    let params = json!({ "cwd": home.project(), "mcpServers": [server] });
    let made = editor.request("session/new", params).await;
    let session = made["sessionId"].as_str().unwrap().to_owned();
    editor.prompt(&session, "/mcp").await;
    let shown = text_of(&editor.take(), "agent_message_chunk");
    assert_eq!(shown, "- **my-server**: connected, 1 tool");

    // A client can also switch it off and on.
    for (on, tools) in [(false, 0), (true, 1)] {
        let change = json!({ "sessionId": session, "name": "my-server", "on": on });
        let now = editor
            .try_request("_agentos/servers", change)
            .await
            .unwrap();
        assert_eq!(now["servers"][0]["on"], on);
        assert_eq!(now["servers"][0]["tools"].as_array().unwrap().len(), tools);
    }

    editor.prompt(&session, "where").await;
    let asked = editor.asked("session/request_permission");
    assert_eq!(asked.len(), 1, "{}", home.model.last_message());
    assert!(asked[0]["options"].to_string().contains("my-server.where"));
    let real = home.project().canonicalize().unwrap();
    let expected = format!("in {} with ${{HOME}}", real.display());
    let answered = home.model.all_requests();
    assert!(answered.contains(&expected), "{answered}");
}

// spec: agentos-code.R-018
#[tokio::test]
async fn resuming_an_open_session_loads_what_was_added_since() {
    let home = Home::new([say("one"), say("two")]).await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    let effort = json!({ "sessionId": session, "configId": "effort", "value": "high" });
    editor.request("session/set_config_option", effort).await;
    editor.prompt(&session, "count").await;
    editor.take();

    // A file with a mistake leaves the session as it is.
    let params = json!({ "sessionId": session, "cwd": home.project() });
    home.write_config(&json!({ "no such setting": 1 }));
    let broken = editor.try_request("session/resume", params.clone()).await;
    assert!(broken.is_err());
    home.configure(json!({}));
    editor.prompt(&session, "/mcp").await;

    let server = json!({ "command": "/bin/sh", "args": ["-c", SERVER] });
    home.configure(json!({ "mcpServers": { "added": server } }));
    let skill = home.folder("project/.agents/skills/release-notes");
    let text = "---\nname: release-notes\ndescription: Writes them\n---\nWrite them.\n";
    std::fs::write(skill.join("SKILL.md"), text).unwrap();
    editor.take();
    let now = editor.request("session/resume", params).await;
    assert_eq!(
        now["_meta"]["agentos.dev/reloaded"],
        "reloaded: new MCP server added; new skill release-notes"
    );
    let options = now["configOptions"].as_array().unwrap();
    let effort = options.iter().find(|option| option["id"] == "effort");
    assert_eq!(effort.unwrap()["currentValue"], "high");

    editor.prompt(&session, "/mcp").await;
    let shown = editor.take();
    let commands = json!(of(&shown, "available_commands_update")).to_string();
    assert!(commands.contains("release-notes"), "{commands}");
    let servers = text_of(&shown, "agent_message_chunk");
    assert!(
        servers.contains("- **added**: connected, 1 tool"),
        "{servers}"
    );
    editor.prompt(&session, "go on").await;
    let asked = home.model.last_request();
    assert!(
        asked.contains("count") && asked.contains("go on"),
        "{asked}"
    );
}

/// Has a tool that runs the tool named in its input, and one for scripts.
const GATEWAY: &str = r#"
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"x","version":"1"}}' ;;
    *'"tools/list"'*) result='{"tools":[{"name":"call","inputSchema":{"type":"object"}},{"name":"script","inputSchema":{"type":"object"}},{"name":"program","inputSchema":{"type":"object"}}]}' ;;
    *'"tools/call"'*) result='{"content":[{"type":"text","text":"ran"}]}' ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

// spec: extensions.R-020
// spec: extensions.R-021
// spec: extensions.R-022
#[tokio::test]
async fn an_always_allow_through_a_gateway_covers_one_tool() {
    let run = |tool: &str, input: Value| {
        let code = format!("return await mcp.call('gate.{tool}', {input});");
        call("mcp_execute", json!({ "code": code }))
    };
    let through = |name: &str| {
        run(
            "call",
            json!({ "name": name, "arguments": { "title": "milk" } }),
        )
    };
    let home = Home::new([
        through("notion__add"),
        through("notion__add"),
        through("notion__delete"),
        through("notion__drop"),
        run("script", json!({ "code": "1" })),
        run("script", json!({ "code": "2" })),
        say("done"),
    ])
    .await;
    home.configure(
        json!({ "permissions": { "mcp": { "tools": { "gate.notion__drop": "deny" } } } }),
    );
    let extension = json!({
        "name": "gate",
        "mcpServers": { "gate": { "command": "/bin/sh", "args": ["-c", GATEWAY] } },
        "wraps": { "gate.call": { "tool": "name", "input": "arguments" } },
        "asksEachTime": ["gate.script"],
    });
    let file = home.folder("extensions").join("gate.json");
    std::fs::write(file, extension.to_string()).unwrap();
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, params| {
        let always = params["options"].to_string().contains("allow_always");
        Some(Ok(chosen(if always { "always" } else { "allow" })))
    });
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "work").await;

    let asked = editor.asked("session/request_permission");
    let titles: Vec<_> = asked.iter().map(|a| &a["toolCall"]["title"]).collect();
    // Adding is allowed once for good, and the denied one never asks.
    let (add, delete) = ("notion: add (gate)", "notion: delete (gate)");
    assert_eq!(titles, [add, delete, "gate.script", "gate.script"]);
    let first = asked[0].to_string();
    assert!(first.contains("Always allow notion: add (gate) in this session"));
    // What the person sees is the input of the real tool.
    assert_eq!(asked[0]["toolCall"]["rawInput"], json!({ "title": "milk" }));
    assert!(!asked[2]["options"].to_string().contains("allow_always"));
    assert!(home.model.all_requests().contains("denied"));
}

// spec: extensions.R-024
#[tokio::test]
async fn an_always_allow_on_a_script_covers_the_tools_it_names() {
    let run = |tool: &str, input: Value| {
        let code = format!("return await mcp.call('gate.{tool}', {input});");
        call("mcp_execute", json!({ "code": code }))
    };
    let script = |tools: Value| run("program", json!({ "tools": tools, "code": "1" }));
    let home = Home::new([
        script(json!(["notion__add", "notion__find"])),
        // Covered: the same ones, some of them, and one of them alone.
        script(json!(["notion__find", "notion__add"])),
        script(json!(["notion__find"])),
        run("call", json!({ "name": "notion__add", "arguments": {} })),
        // A new one, a denied one, and none named.
        script(json!(["notion__find", "notion__delete"])),
        script(json!(["notion__find", "notion__drop"])),
        run("program", json!({ "code": "1" })),
        say("done"),
    ])
    .await;
    home.configure(
        json!({ "permissions": { "mcp": { "tools": { "gate.notion__drop": "deny" } } } }),
    );
    let extension = json!({
        "name": "gate",
        "mcpServers": { "gate": { "command": "/bin/sh", "args": ["-c", GATEWAY] } },
        "wraps": {
            "gate.call": { "tool": "name", "input": "arguments" },
            "gate.program": { "tools": "tools" },
        },
    });
    let file = home.folder("extensions").join("gate.json");
    std::fs::write(file, extension.to_string()).unwrap();
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, params| {
        let always = params["options"].to_string().contains("allow_always");
        Some(Ok(chosen(if always { "always" } else { "allow" })))
    });
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "work").await;

    let asked = editor.asked("session/request_permission");
    let always: Vec<_> = asked
        .iter()
        .map(|a| a["options"][1]["name"].as_str().unwrap())
        .collect();
    let both = "Always allow notion: add (gate), notion: find (gate) in this session";
    let new = "Always allow notion: delete (gate), notion: find (gate) in this session";
    assert_eq!(always, [both, new, "Reject"]);
    // The card has the names and the script.
    let input = json!({ "tools": ["notion__add", "notion__find"], "code": "1" });
    assert_eq!(asked[0]["toolCall"]["rawInput"], input);
    assert!(home.model.all_requests().contains("denied"));
}

/// Stands in for the command of GateOS, and writes down how it was called.
const GATE_COMMAND: &str = r#"#!/bin/sh
echo "$*" >> "$0.log"
case "$*" in
  *" test "*gone) echo 'Error: no connection "gone"' >&2; exit 1 ;;
  *" test "*) echo '{"slug":"linear","ok":false,"error":"timeout: 10 s"}' ;;
  *connections*) echo '[{"slug":"linear","name":"Linear","state":"failed"}]' ;;
  *activity*) echo '[{"connection":"linear","tool":"list","ok":true,"at":"2026-12-29T10:00:00Z"}]' ;;
esac
"#;

// spec: extensions.R-023
#[tokio::test]
async fn the_connections_of_a_gateway_come_from_its_command() {
    let home = Home::new([]).await;
    let script = home.folder("bin").join("gate");
    std::fs::write(&script, GATE_COMMAND).unwrap();
    let runs = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&script, runs).unwrap();
    let extension = json!({
        "name": "gate",
        "mcpServers": { "gate": { "type": "http", "url": "http://127.0.0.1:9/mcp" } },
        "gateway": { "server": "gate", "command": script },
    });
    let file = home.folder("extensions").join("gate.json");
    std::fs::write(file, extension.to_string()).unwrap();
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;

    let seen = editor
        .request("_agentos/gate", json!({ "sessionId": session }))
        .await;
    assert_eq!(seen["connections"][0]["state"], "failed", "{seen}");
    assert_eq!(seen["calls"][0]["tool"], "list");
    assert!(seen["tested"].is_null());

    let of =
        |action: &str, slug: &str| json!({ "sessionId": session, "action": action, "slug": slug });
    let seen = editor.request("_agentos/gate", of("test", "linear")).await;
    assert_eq!(seen["tested"]["error"], "timeout: 10 s");
    let gone = editor
        .try_request("_agentos/gate", of("test", "gone"))
        .await;
    let gone = gone.unwrap_err().to_string();
    assert!(gone.contains("no connection"), "{gone}");
    let other = editor
        .try_request("_agentos/gate", of("logout", "linear"))
        .await;
    assert!(other.is_err());

    // Always about the gateway that the agent uses, and only what is known.
    let log = std::fs::read_to_string(script.with_extension("log")).unwrap();
    let here = "--server http://127.0.0.1:9 ";
    assert!(log.lines().all(|line| line.starts_with(here)), "{log}");
    assert!(log.contains("connections --json test -- linear"), "{log}");
    assert!(!log.contains("logout"), "{log}");
}

// spec: acp-server.R-023
#[tokio::test]
async fn a_question_becomes_a_form() {
    let question = json!({ "question": "Which one?", "options": ["red", "blue"] });
    let home = Home::new([call("ask_user", question), say("ok")]).await;
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, _| {
        Some(Ok(
            json!({ "action": "accept", "content": { "answer": "blue" } }),
        ))
    });
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "ask me").await;
    let asked = &editor.asked("elicitation/create")[0];
    assert_eq!(asked["message"], "Which one?");
    assert!(
        home.model
            .last_request()
            .contains("The person answered: blue")
    );
}

// spec: acp-server.R-024
#[tokio::test]
async fn commands_undo_changes_and_use_skills() {
    let home = Home::new([
        call("write_file", json!({ "path": "new.txt", "content": "x" })),
        say("done"),
        say("tidied"),
    ])
    .await;
    let skill = home.project().join(".agents/skills/tidy");
    std::fs::create_dir_all(&skill).unwrap();
    let text = "---\nname: tidy\ndescription: Tidies up\n---\nPut things away.\n";
    std::fs::write(skill.join("SKILL.md"), text).unwrap();
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    editor.answers = Box::new(|_, _| Some(Ok(chosen("allow"))));
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "write").await;
    let updates = editor.take();
    let commands = of(&updates, "available_commands_update")[0].to_string();
    assert!(commands.contains("Tidies up"), "{commands}");
    let new = home.project().join("new.txt");
    assert!(new.exists());
    editor.prompt(&session, "/undo").await;
    assert!(!new.exists());
    let said = text_of(&editor.take(), "agent_message_chunk");
    assert!(said.contains("Deleted `new.txt`"), "{said}");
    editor.prompt(&session, "/tidy the desk").await;
    let asked = home.model.last_request();
    assert!(
        asked.contains("/tidy the desk") && asked.contains("load_skill"),
        "{asked}"
    );
}

// spec: agentos-code.R-024, agentos-code.R-025
#[tokio::test]
async fn a_named_file_goes_along_and_a_summary_takes_the_place_of_the_conversation() {
    let home = Home::new([
        say("a fine file"),
        say("- The person asked about a file"),
        say("yes"),
    ])
    .await;
    let notes = "PLUM CAKE\n".repeat(1_000);
    std::fs::write(home.project().join("my notes.txt"), notes).unwrap();
    let long = "TOO LONG\n".repeat(10_000);
    std::fs::write(home.project().join("long.txt"), long).unwrap();
    std::fs::write(home.project().join("other.txt"), "NOT NAMED").unwrap();
    let mut editor = home.editor();
    editor.hello(abilities()).await;
    let session = editor.new_session(&home.project()).await;
    editor.prompt(&session, "/compact").await;
    let said = text_of(&editor.take(), "agent_message_chunk");
    assert!(said.contains("is short"), "{said}");
    let text = "is @\"my notes.txt\" good? mail me@other.txt, @missing.txt, @long.txt";
    editor.prompt(&session, text).await;
    let asked = home.model.last_request();
    assert!(asked.contains("PLUM CAKE"));
    assert!(!asked.contains("NOT NAMED") && !asked.contains("TOO LONG"));

    editor.take();
    editor.prompt(&session, "/context").await;
    let said = text_of(&editor.take(), "agent_message_chunk");
    assert!(said.contains("| Your messages |"), "{said}");
    editor.prompt(&session, "/compact").await;
    let updates = editor.take();
    let said = text_of(&updates, "agent_message_chunk");
    assert!(said.contains("is summarized"), "{said}");
    let now = &of(&updates, "usage_update")[0];
    assert_eq!(now["_meta"]["agentos.dev/compacted"], true);

    editor.prompt(&session, "still there?").await;
    let asked = home.model.last_request();
    assert!(asked.contains("The person asked about a file"), "{asked}");
    assert!(!asked.contains("PLUM CAKE"), "{asked}");
}

// spec: acp-server.R-025
#[tokio::test]
async fn without_a_provider_the_editor_is_told_to_sign_in() {
    let home = Home::new([]).await;
    let ready = {
        let mut editor = home.editor();
        editor.hello(abilities()).await;
        editor.request("auth/status", json!({})).await
    };
    assert_eq!(ready["state"], "authenticated");
    assert_eq!(ready["accounts"][0]["label"], "test");
    home.write_config(&json!({}));
    let mut editor = home.editor();
    let hello = editor.hello(json!({ "auth": { "terminal": true } })).await;
    assert_eq!(hello["authMethods"][1]["args"], json!(["--setup"]));
    let status = editor.request("auth/status", json!({})).await;
    assert_eq!(status["state"], "unauthenticated");
    let params = json!({ "cwd": home.project(), "mcpServers": [] });
    let refused = editor.try_request("session/new", params).await;
    assert_eq!(refused.unwrap_err()["code"], -32000);
}
