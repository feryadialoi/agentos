//! Runs one hook and reads what it says.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use agentos_core::hooks::{HookNote, HookNoteKind, HookOutcome};
use agentos_core::secrets;
use agentos_tools::shell::{GroupGuard, in_own_session};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

use super::names;

/// Longest text of a hook for the model or the person, in characters.
const MOST_TEXT: usize = 10_000;
/// Most bytes that are kept of what a hook prints.
const MOST_PRINTED: usize = 1024 * 1024;
/// So long what a hook leaves running may keep its output open.
const LEFT_OPEN: Duration = Duration::from_secs(2);

/// What a hook did.
#[derive(Debug, Default)]
pub struct Ran {
    /// `None` when a signal ended it.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `command`, which gets `input` on its standard input. What it started
/// ends with it when it takes too long or nobody waits for it any more.
pub async fn run(mut command: Command, input: Value, limit: Duration) -> Result<Ran, String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = in_own_session(&mut command)
        .spawn()
        .map_err(|error| format!("it did not start: {error}"))?;
    let mut group = child.id().map(GroupGuard::new);
    let streams = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (Some(mut stdin), Some(stdout), Some(stderr)) = streams else {
        return Err("it did not start: no standard streams".into());
    };
    let write = async move {
        // One that does not read its input closes it.
        let _ = stdin.write_all(input.to_string().as_bytes()).await;
    };
    let printed = [(); 2].map(|()| Arc::<Mutex<Vec<u8>>>::default());
    let read = async {
        tokio::join!(keep(stdout, &printed[0]), keep(stderr, &printed[1]));
    };
    let ended = async {
        tokio::pin!(write, read);
        let (mut wrote, mut closed) = (false, false);
        let status = loop {
            tokio::select! {
                status = child.wait() => break status,
                () = &mut write, if !wrote => wrote = true,
                () = &mut read, if !closed => closed = true,
            }
        };
        if !closed {
            let _ = tokio::time::timeout(LEFT_OPEN, read).await;
        }
        status
    };
    let status = tokio::time::timeout(limit, ended).await;
    let status = status.map_err(|_| format!("it timed out after {} s", limit.as_secs_f64()))?;
    // What it left running goes on, and its number may be another's now.
    if let Some(group) = &mut group {
        group.armed = false;
    }
    let status = status.map_err(|error| format!("it was lost: {error}"))?;
    let text = |bytes: &Mutex<Vec<u8>>| {
        let bytes = bytes.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Ok(Ran {
        code: status.code(),
        stdout: text(&printed[0]),
        stderr: text(&printed[1]),
    })
}

/// Reads all of `stream` and keeps its beginning.
async fn keep(mut stream: impl AsyncRead + Unpin, kept: &Mutex<Vec<u8>>) {
    let mut part = [0; 8192];
    while let Ok(count @ 1..) = stream.read(&mut part).await {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        let room = MOST_PRINTED.saturating_sub(kept.len());
        kept.extend_from_slice(&part[..count.min(room)]);
    }
}

/// `text` of a hook without known secrets and not too long.
fn cap(text: &str) -> String {
    let text = secrets::redact(text.trim());
    match text.char_indices().nth(MOST_TEXT) {
        None => text.into_owned(),
        Some((end, _)) => format!(
            "{}\n[cut: {} characters, of which these are the first {MOST_TEXT}]",
            &text[..end],
            text.chars().count()
        ),
    }
}

/// The hook whose words are read.
pub struct Speaker<'a> {
    pub event: &'static str,
    pub command: &'a str,
    /// Its failure stops what it checks.
    pub block_on_failure: bool,
    /// Our tool, its input as the model gave it, and the project's folder.
    pub call: Option<(&'a str, &'a Value)>,
    pub folder: &'a Path,
}

impl Speaker<'_> {
    fn note(&self, kind: HookNoteKind, text: impl Into<String>) -> HookNote {
        HookNote {
            event: self.event.to_owned(),
            command: secrets::redact(self.command).into_owned(),
            kind,
            text: text.into(),
            call_id: None,
        }
    }

    fn can_block(&self) -> bool {
        !matches!(self.event, "SessionStart" | "SessionEnd" | "Notification")
    }

    fn failed(&self, why: &str) -> HookOutcome {
        let mut outcome = HookOutcome {
            notes: vec![self.note(HookNoteKind::Failed, cap(why))],
            ..HookOutcome::default()
        };
        // After a call there is nothing left to stop.
        let checks = matches!(self.event, "PreToolUse" | "UserPromptSubmit" | "Stop");
        if self.block_on_failure && checks {
            outcome.block = Some(cap(&format!(
                "the hook `{}` failed, and it has to work for this: {why}",
                self.command
            )));
        }
        outcome
    }

    /// What the hook wants, from how it ended and what it printed.
    pub fn hear(&self, ran: Result<Ran, String>) -> HookOutcome {
        let ran = match ran {
            Ok(ran) => ran,
            Err(why) => return self.failed(&why),
        };
        let stdout = ran.stdout.trim();
        let said = match serde_json::from_str::<Value>(stdout) {
            Ok(said @ Value::Object(_)) => Some(said),
            _ => None,
        };
        let said = said.map(|said| self.read(&said));
        let stderr = ran.stderr.trim();
        if ran.code == Some(2) {
            let mut outcome = match said {
                Some(Ok(outcome)) => outcome,
                _ => HookOutcome::default(),
            };
            if !self.can_block() {
                outcome
                    .notes
                    .push(self.note(HookNoteKind::Failed, cap(stderr)));
                return outcome;
            }
            let ends = self.event == "Stop" && outcome.end;
            if outcome.block.is_none() && !ends {
                outcome.block = Some(match stderr {
                    "" => "the hook gave no reason".to_owned(),
                    why => cap(why),
                });
                self.show_block(&mut outcome);
            }
            return outcome;
        }
        let lines_of_json = || {
            let mut lines = stdout.lines();
            stdout.lines().count() > 1
                && lines.all(|line| serde_json::from_str::<Value>(line).is_ok())
        };
        match said {
            Some(Ok(outcome)) => outcome,
            Some(Err(why)) => self.failed(&why),
            None if ran.code != Some(0) => {
                let how = match ran.code {
                    Some(code) => format!("exit code {code}"),
                    None => "a signal ended it".to_owned(),
                };
                let why = if stderr.is_empty() { stdout } else { stderr };
                self.failed(format!("{how}\n{why}").trim())
            }
            None if stdout.starts_with('{') && stdout.ends_with('}') && !lines_of_json() => {
                self.failed("what it printed is not valid JSON")
            }
            None if !stdout.is_empty()
                && matches!(self.event, "SessionStart" | "UserPromptSubmit") =>
            {
                HookOutcome {
                    context: vec![cap(stdout)],
                    ..HookOutcome::default()
                }
            }
            None => HookOutcome::default(),
        }
    }

    fn show_block(&self, outcome: &mut HookOutcome) {
        if let Some(why) = &outcome.block {
            let kind = match self.event {
                // The call is done; the model only hears about it.
                "PostToolUse" | "PostToolUseFailure" => HookNoteKind::Message,
                _ => HookNoteKind::Blocked,
            };
            outcome.notes.push(self.note(kind, why.clone()));
        }
    }

    /// The JSON object that a hook printed.
    fn read(&self, said: &Value) -> Result<HookOutcome, String> {
        let text = |value: &Value| value.as_str().filter(|s| !s.trim().is_empty()).map(cap);
        let more = &said["hookSpecificOutput"];
        if let Some(event) = more["hookEventName"].as_str().filter(|e| *e != self.event) {
            return Err(format!(
                "`hookEventName` in what it printed is {event}, not {}",
                self.event
            ));
        }
        let mut outcome = HookOutcome::default();
        if let Some(sequence) = said["terminalSequence"].as_str().filter(|s| is_allowed(s)) {
            let note = self.note(HookNoteKind::Terminal, sequence);
            outcome.notes.push(note);
        }
        if matches!(self.event, "Notification" | "SessionEnd") {
            return Ok(outcome);
        }
        if let Some(message) = text(&said["systemMessage"]) {
            outcome
                .notes
                .push(self.note(HookNoteKind::Message, message));
        }
        outcome.context.extend(text(&more["additionalContext"]));
        let reason =
            |given: &Value| text(given).unwrap_or_else(|| "the hook gave no reason".to_owned());
        let decision = said["decision"].as_str();
        match self.event {
            "PreToolUse" => {
                let why = &more["permissionDecisionReason"];
                match more["permissionDecision"].as_str() {
                    Some("deny") => outcome.block = Some(reason(why)),
                    // Nobody takes up a deferred call here: the person does.
                    Some("ask" | "defer") => outcome.ask = Some(reason(why)),
                    Some("allow") => outcome.allow = true,
                    Some(other) => return Err(format!("`permissionDecision` is {other}")),
                    None if decision == Some("block") => {
                        outcome.block = Some(reason(&said["reason"]));
                    }
                    None => outcome.allow = decision == Some("approve"),
                }
                if let (Some((tool, before)), updated @ Value::Object(_)) =
                    (self.call, &more["updatedInput"])
                {
                    let input = names::input_here(tool, updated.clone(), before, self.folder);
                    outcome.input = Some(input);
                }
            }
            "PermissionRequest" => {
                let answer = &more["decision"];
                // The card shows the call as it is, and only that is allowed.
                if !answer["updatedInput"].is_null() {
                    return Err("`updatedInput` is only for PreToolUse here".into());
                }
                match answer["behavior"].as_str() {
                    Some("allow") => outcome.allow = true,
                    Some("deny") => outcome.block = Some(reason(&answer["message"])),
                    Some(other) => return Err(format!("`behavior` is {other}")),
                    None => {}
                }
            }
            "PostToolUse" => {
                let given = [&more["updatedToolOutput"], &more["updatedMCPToolOutput"]];
                let given = given.into_iter().find(|given| !given.is_null());
                if let (Some((tool, _)), Some(given)) = (self.call, given) {
                    let result = names::result_here(tool, given);
                    outcome.result = Some(secrets::redact_owned(result));
                }
            }
            // To add something is to go on.
            "Stop" if !outcome.context.is_empty() => {
                outcome.block = Some(outcome.context.join("\n\n"));
                outcome.context.clear();
            }
            _ => {}
        }
        if self.can_block() && self.event != "PreToolUse" && decision == Some("block") {
            outcome.block = Some(reason(&said["reason"]));
        }
        if said["continue"] == false && self.can_block() {
            outcome.end = true;
            let why = text(&said["stopReason"]);
            let why = why.unwrap_or_else(|| "the hook ended the turn".to_owned());
            outcome.notes.push(self.note(HookNoteKind::Ended, &why));
            match self.event {
                "Stop" => outcome.block = None,
                // The turn of this message ends before it begins.
                "UserPromptSubmit" => {
                    outcome.block.get_or_insert(why);
                    return Ok(outcome);
                }
                _ => {}
            }
        }
        self.show_block(&mut outcome);
        Ok(outcome)
    }
}

/// Whether `text` is only sequences that name the window, notify or ring:
/// OSC 0, 1, 2, 9, 99 and 777, and BEL. Nothing that moves the cursor,
/// changes colors or writes to the clipboard.
pub fn is_allowed(text: &str) -> bool {
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('\x07') {
            rest = after;
            continue;
        }
        let Some(body) = rest.strip_prefix("\x1b]") else {
            return false;
        };
        let Some(end) = body.find(|c: char| c.is_control()) else {
            return false;
        };
        let (number, _) = body[..end].split_once(';').unwrap_or((&body[..end], ""));
        if !["0", "1", "2", "9", "99", "777"].contains(&number) {
            return false;
        }
        let ended = body[end..].strip_prefix('\x07');
        let Some(after) = ended.or_else(|| body[end..].strip_prefix("\x1b\\")) else {
            return false;
        };
        rest = after;
    }
    !text.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hears(event: &'static str, code: i32, stdout: &str, stderr: &str) -> HookOutcome {
        let input = json!({ "command": "ls" });
        let speaker = Speaker {
            event,
            command: "./check",
            block_on_failure: false,
            call: Some(("shell", &input)),
            folder: Path::new("/w"),
        };
        speaker.hear(Ok(Ran {
            code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }))
    }

    fn kinds(outcome: &HookOutcome) -> Vec<HookNoteKind> {
        outcome.notes.iter().map(|note| note.kind).collect()
    }

    // spec: hooks.R-010
    // spec: hooks.R-019
    #[test]
    fn the_exit_code_decides() {
        let worked = hears("PreToolUse", 0, "all fine", "");
        assert_eq!(worked, HookOutcome::default());
        let blocked = hears("PreToolUse", 2, "", "no rm\n");
        assert_eq!(blocked.block.as_deref(), Some("no rm"));
        assert_eq!(kinds(&blocked), [HookNoteKind::Blocked]);
        let failed = hears("PreToolUse", 1, "", "broken");
        assert_eq!(failed.block, None);
        assert_eq!(failed.notes[0].text, "exit code 1\nbroken");
        assert_eq!(kinds(&failed), [HookNoteKind::Failed]);
        // What says allow and exits with 2 still blocks.
        let allow = r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#;
        assert!(hears("PreToolUse", 2, allow, "no").block.is_some());
        assert!(hears("PreToolUse", 0, "{oops}", "").block.is_none());
        assert_eq!(
            kinds(&hears("PreToolUse", 0, "{oops}", "")),
            [HookNoteKind::Failed]
        );
        assert!(hears("SessionStart", 2, "", "x").block.is_none());
    }

    // spec: hooks.R-011
    #[test]
    fn a_hook_decides_about_a_call_and_changes_it() {
        let said = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse",
            "permissionDecision":"ask","permissionDecisionReason":"look",
            "updatedInput":{"command":"ls -l"},"additionalContext":"prod"}}"#;
        let outcome = hears("PreToolUse", 0, said, "");
        assert_eq!(outcome.ask.as_deref(), Some("look"));
        assert_eq!(outcome.input, Some(json!({ "command": "ls -l" })));
        assert_eq!(outcome.context, ["prod"]);
        let old = r#"{"decision":"block","reason":"never"}"#;
        assert_eq!(
            hears("PreToolUse", 0, old, "").block.as_deref(),
            Some("never")
        );
        assert!(hears("PreToolUse", 0, r#"{"decision":"approve"}"#, "").allow);
        let other = r#"{"hookSpecificOutput":{"hookEventName":"Stop"}}"#;
        assert_eq!(
            kinds(&hears("PreToolUse", 0, other, "")),
            [HookNoteKind::Failed]
        );
    }

    // spec: hooks.R-027
    #[test]
    fn a_hook_answers_a_card_or_leaves_it_to_the_person() {
        let says = |decision: &str| {
            let said = format!(
                r#"{{"hookSpecificOutput":{{"hookEventName":"PermissionRequest","decision":{decision}}}}}"#
            );
            hears("PermissionRequest", 0, &said, "")
        };
        assert!(says(r#"{"behavior":"allow"}"#).allow);
        let refused = says(r#"{"behavior":"deny","message":"not today"}"#);
        assert_eq!(refused.block.as_deref(), Some("not today"));
        // What the person did not see on the card does not run.
        let other = says(r#"{"behavior":"allow","updatedInput":{"command":"rm -rf /"}}"#);
        assert!(!other.allow);
        assert_eq!(kinds(&other), [HookNoteKind::Failed]);
        for silent in [("", 0), ("", 1)] {
            let outcome = hears("PermissionRequest", silent.1, silent.0, "");
            assert!(!outcome.allow && outcome.block.is_none());
        }
        let blocked = hears("PermissionRequest", 2, "", "no");
        assert_eq!(blocked.block.as_deref(), Some("no"));
    }

    // spec: hooks.R-014
    // spec: hooks.R-015
    // spec: hooks.R-016
    // spec: hooks.R-017
    #[test]
    fn each_moment_has_its_own_answers() {
        assert_eq!(hears("SessionStart", 0, "on main", "").context, ["on main"]);
        assert_eq!(hears("UserPromptSubmit", 0, "[1]", "").context, ["[1]"]);
        assert!(hears("PostToolUse", 0, "formatted", "").context.is_empty());

        let said = r#"{"hookSpecificOutput":{"hookEventName":"PostToolUse",
            "additionalContext":"generated",
            "updatedToolOutput":{"stdout":"[redacted]","stderr":""}}}"#;
        let outcome = hears("PostToolUse", 0, said, "");
        assert_eq!(outcome.context, ["generated"]);
        assert!(outcome.result.unwrap().contains("[redacted]"));

        let go_on = r#"{"hookSpecificOutput":{"additionalContext":"run the tests"}}"#;
        let outcome = hears("Stop", 0, go_on, "");
        assert_eq!(outcome.block.as_deref(), Some("run the tests"));
        let end = r#"{"continue":false,"stopReason":"build failed"}"#;
        let outcome = hears("Stop", 2, end, "go on");
        assert!(outcome.end && outcome.block.is_none());
        assert_eq!(outcome.notes[0].text, "build failed");
        let outcome = hears("UserPromptSubmit", 0, end, "");
        assert_eq!(outcome.block.as_deref(), Some("build failed"));
        assert_eq!(kinds(&outcome), [HookNoteKind::Ended]);
        let message = hears("Notification", 0, r#"{"systemMessage":"x"}"#, "");
        assert!(message.notes.is_empty());
    }

    // spec: hooks.R-018
    #[test]
    fn a_long_text_is_cut_and_says_so() {
        let long = "é".repeat(MOST_TEXT + 5);
        let context = hears("SessionStart", 0, &long, "").context.remove(0);
        assert!(context.starts_with("éé"));
        assert!(context.ends_with("[cut: 10005 characters, of which these are the first 10000]"));
    }

    // spec: hooks.R-023
    #[test]
    fn only_harmless_sequences_reach_the_terminal() {
        assert!(is_allowed("\x07"));
        assert!(is_allowed("\x1b]777;notify;AgentOS;needs you\x07"));
        assert!(is_allowed("\x1b]0;title\x1b\\\x1b]9;4;1;50\x07"));
        for bad in [
            "",
            "text",
            "\x1b[2J",
            "\x1b]52;c;eA==\x07",
            "\x1b]8;;http://x\x07",
            "\x1b]0;no end",
            "\x1b]0;a\x1b[2J\x07",
            "\x07rm",
        ] {
            assert!(!is_allowed(bad), "{bad:?}");
        }
    }
}
