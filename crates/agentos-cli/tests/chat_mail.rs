//! The plain chat in a terminal: messages of other agents, and a program that
//! answers its cards.

#[allow(dead_code)]
#[path = "acp/editor.rs"]
mod editor;
#[path = "acp/fleet.rs"]
mod fleet;

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin};

use editor::{Home, Step};
use fleet::add_fleet;

/// The chat in a terminal of its own.
struct Chat {
    process: Child,
    input: Arc<tokio::sync::Mutex<ChildStdin>>,
    printed: Arc<Mutex<Vec<u8>>>,
}

impl Chat {
    fn open(home: &Home, more: &str) -> Self {
        let run = format!(
            "stty rows 40 cols 140; exec '{}' chat {more}",
            env!("CARGO_BIN_EXE_agentos")
        );
        let mut command = home.command("script");
        if cfg!(target_os = "macos") {
            command.args(["-q", "/dev/null", "sh", "-c", &run]);
        } else {
            command.args(["-qfec", &run, "/dev/null"]);
        }
        let mut process = command
            .current_dir(home.project())
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color")
            .spawn()
            .unwrap();
        let printed = Arc::new(Mutex::new(Vec::new()));
        let (mut output, seen) = (process.stdout.take().unwrap(), printed.clone());
        let input = Arc::new(tokio::sync::Mutex::new(process.stdin.take().unwrap()));
        let answers = input.clone();
        tokio::spawn(async move {
            let mut bytes = [0; 4096];
            while let Ok(count @ 1..) = output.read(&mut bytes).await {
                let bytes = &bytes[..count];
                seen.lock().unwrap().extend_from_slice(bytes);
                // Where the cursor is, and what the terminal can do.
                for (asked, answer) in [("\x1b[6n", "\x1b[1;1R"), ("\x1b[c", "\x1b[?62c")] {
                    if String::from_utf8_lossy(bytes).contains(asked) {
                        let _ = answers.lock().await.write_all(answer.as_bytes()).await;
                    }
                }
            }
        });
        Self {
            input,
            process,
            printed,
        }
    }

    async fn press(&self, keys: &str) {
        let mut input = self.input.lock().await;
        input.write_all(keys.as_bytes()).await.unwrap();
        input.flush().await.unwrap();
    }

    fn printed(&self) -> String {
        String::from_utf8_lossy(&self.printed.lock().unwrap()).into_owned()
    }

    /// Waits until this holds.
    async fn until(&self, what: &str, holds: impl Fn(&str) -> bool) {
        let begun = Instant::now();
        while !holds(&self.printed()) {
            let took = begun.elapsed();
            assert!(took.as_secs() < 30, "never {what}:\n{}", self.printed());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Ends it; returns all that it printed.
    async fn quit(mut self) -> String {
        self.press("/quit\r").await;
        let ended = tokio::time::timeout(Duration::from_secs(20), self.process.wait());
        ended.await.expect("it does not end").unwrap();
        self.until("the last words", |all| all.contains("Go on:"))
            .await;
        self.printed()
    }
}

/// The names that the connections to the others had, in order.
fn names(home: &Home) -> Vec<String> {
    let names = std::fs::read_to_string(home.folder("bin").join("fleet.names"));
    names.unwrap_or_default().lines().map(Into::into).collect()
}

fn mails(folder: &Path) -> Vec<String> {
    let files = std::fs::read_dir(folder).into_iter().flatten();
    let files = files.map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap());
    files.collect()
}

// spec: extensions.R-015
// spec: extensions.R-016
// spec: extensions.R-019
// spec: extensions.R-028
#[tokio::test]
async fn the_plain_chat_reads_messages_of_other_agents() {
    let waits = "touch begun; while [ ! -e go ]; do sleep 0.05; done";
    let home = Home::new([
        Step::Text("it is safe".into()),
        Step::Calls(vec![("shell".into(), json!({ "command": waits }))]),
        Step::Text("both done".into()),
    ])
    .await;
    home.configure(json!({ "permissions": { "default": "allow" } }));
    add_fleet(&home);
    let chat = Chat::open(&home, "");
    chat.until("ready", |_| names(&home).len() == 1).await;

    // What the person writes to it comes back as its message.
    chat.press("/fleet\r").await;
    chat.until("the others", |all| all.contains("codex.a.1"))
        .await;
    chat.press("\r").await;
    chat.press("is it safe?\r").await;
    // Nothing runs, so it starts a turn.
    let asked = |text: &str| home.model.all_requests().contains(text);
    chat.until("the first message", |_| asked("is it safe?"))
        .await;
    assert!(asked("not the person"));
    chat.until("the answer", |all| all.contains("safe")).await;

    // A turn that runs reads the next one at its next step.
    chat.press("\tgo to work\r").await;
    let begun = home.project().join("begun");
    chat.until("at work", |_| begun.exists()).await;
    chat.press("\tand this?\r").await;
    let waiting = home.folder(".agentos/acp/sessions");
    let waits = |text: &str| mails(&waiting).iter().any(|mail| mail.contains(text));
    chat.until("kept", |_| waits("and this?")).await;
    std::fs::write(home.project().join("go"), "").unwrap();
    chat.until("the second message", |_| asked("and this?"))
        .await;
    assert!(home.model.last_request().contains("go to work"));
    chat.until("read", |_| !waits("and this?")).await;

    // Another agent takes the place of this one, not of its name.
    chat.press("\t/reload\r").await;
    chat.until("a new connection", |_| names(&home).len() == 2)
        .await;
    chat.until("reloaded", |all| all.contains("eloaded")).await;
    let all = chat.quit().await;
    let (_, id) = all.rsplit_once("--session ").unwrap();
    let id = id.split_whitespace().next().unwrap();

    let chat = Chat::open(&home, &format!("--session {id}"));
    chat.until("open again", |_| names(&home).len() == 3).await;
    chat.until("what was said", |all| all.contains("asks"))
        .await;
    let names = names(&home);
    assert!(names[0].starts_with("fresh."));
    assert!(names.iter().all(|name| *name == names[0]), "{names:?}");
}

// spec: hooks.R-007
// spec: hooks.R-027
// spec: hooks.R-028
#[tokio::test]
async fn whoever_opens_the_chat_can_answer_its_cards() {
    let shell = |command: &str| Step::Calls(vec![("shell".into(), json!({ "command": command }))]);
    let long = format!("touch allowed # {}", "x".repeat(400));
    let home = Home::new([
        shell(&long),
        shell("touch refused"),
        shell("touch by-person"),
        Step::Text("all done".into()),
    ])
    .await;
    add_fleet(&home);
    // The third card is the person's: its hook waits until it is stopped.
    let log = home.folder("log");
    let hook = home.folder("bin").join("decide");
    let script = format!(
        "#!/bin/sh\nread -r call; echo \"$call\" >> {log}/calls\n\
         say() {{ echo \"{{\\\"hookSpecificOutput\\\":{{\\\"hookEventName\\\":\\\"PermissionRequest\\\",\\\"decision\\\":$1}}}}\"; }}\n\
         case \"$call\" in\n\
         *'touch allowed'*) say '{{\"behavior\":\"allow\"}}';;\n\
         *'touch refused'*) say '{{\"behavior\":\"deny\",\"message\":\"the boss said no\"}}';;\n\
         *) echo $$ > {log}/waits; sleep 60;;\nesac\n",
        log = log.display()
    );
    std::fs::write(&hook, script).unwrap();
    let all = [("SessionStart", "sessions"), ("Stop", "stops")].map(|(event, file)| {
        let command = format!("cat >> {0}/{file}; echo >> {0}/{file}", log.display());
        let hooks = json!([{ "hooks": [{ "type": "command", "command": command }] }]);
        (event.to_owned(), hooks)
    });
    let mut hooks: serde_json::Map<_, _> = all.into_iter().collect();
    // The words of a denial pass this one and still arrive with the denial: one
    // step later they would stop the third call before its card.
    let slow = json!([{ "hooks": [{ "type": "command", "command": "sleep 0.3" }] }]);
    hooks.insert("UserPromptSubmit".into(), slow);
    let command = format!("sh {}", hook.display());
    hooks.insert(
        "PermissionRequest".into(),
        json!([{ "matcher": "*", "hooks": [{ "type": "command", "command": command, "timeout": 86400 }] }]),
    );
    // Its own server in place of that of the extension, so no channel.
    let settings = home.project().join("../settings.json");
    let given = json!({
        "hooks": hooks,
        "permissions": { "mode": "ask" },
        "mcpServers": { "fleetos": { "command": "/usr/bin/false" } },
    });
    std::fs::write(&settings, given.to_string()).unwrap();

    let chat = Chat::open(&home, &format!("--settings '{}'", settings.display()));
    chat.until("idle", |all| all.contains("state=idle")).await;
    chat.press("go to work\r").await;
    let made = |name: &str| home.project().join(name).exists();
    chat.until("the card of the person", |_| log.join("waits").exists())
        .await;
    assert!(made("allowed") && !made("refused") && !made("by-person"));
    assert!(home.model.all_requests().contains("the boss said no"));
    chat.press("\r").await;
    chat.until("the end", |_| log.join("stops").exists()).await;
    assert!(made("by-person"));
    let waits = std::fs::read_to_string(log.join("waits")).unwrap();
    let gone = || {
        let mut asks = std::process::Command::new("kill");
        asks.args(["-0", waits.trim()]).stderr(Stdio::null());
        !asks.status().unwrap().success()
    };
    chat.until("the hook stopped", |_| gone()).await;
    assert!(names(&home).is_empty(), "{:?}", names(&home));

    let read = |file: &str| std::fs::read_to_string(log.join(file)).unwrap();
    let heard = |file: &str| -> serde_json::Value {
        serde_json::from_str(read(file).lines().next().unwrap()).unwrap()
    };
    let call = heard("calls");
    assert_eq!(call["tool_name"], "Bash");
    assert_eq!(call["tool_input"]["command"], long.as_str());
    let said = chat.quit().await;
    let (_, id) = said.rsplit_once("--session ").unwrap();
    // The id that opens the conversation again, not a passing one.
    let id = id.split_whitespace().next().unwrap();
    assert_eq!(heard("stops")["session_id"], id);
    assert_eq!(call["session_id"], id);
}
