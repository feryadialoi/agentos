//! Tool calls the way an editor shows them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos_core::events::AutomaticOutcome;
use agentos_tools::fs_safety;
use agentos_tools::host::HostFiles;
use agentos_tools::task_list::TASK_LIST;
use agentos_tools::web_fetch::WEB_FETCH;

use super::plan;
use crate::approval::shown_tool;
use serde_json::{Value, json};

use super::content::text_block;
use crate::chat_text;

/// Longest result shown; the model gets the whole one.
const MAX_SHOWN: usize = 48 * 1024;
/// Up to this size a change is shown with the whole file around it, so that
/// the editor knows its line numbers.
const MAX_WHOLE_FILE: usize = 512 * 1024;

/// The fields of a `tool_call` that follow from its name and input.
pub fn call(id: &str, tool: &str, input: &Value, cwd: &Path) -> Value {
    let (title, kind) = title_and_kind(tool, input);
    let mut out = json!({
        "toolCallId": id,
        "name": tool,
        "title": agentos_core::secrets::redact_owned(title),
        "kind": kind,
        "rawInput": redacted(input),
    });
    if let Some(path) = input["path"].as_str().and_then(|path| place(path, cwd)) {
        out["locations"] = json!([{ "path": path }]);
    }
    out
}

pub fn title_and_kind(tool: &str, input: &Value) -> (String, &'static str) {
    let text = |key: &str| input[key].as_str().map(one_line).unwrap_or_default();
    let within = || match text("path") {
        path if path.is_empty() || path == "." => String::new(),
        path => format!(" in {path}"),
    };
    match tool {
        "read_file" => (format!("Read {}", text("path")), "read"),
        "list_files" => (format!("List files{}", within()), "read"),
        "grep" => (
            format!("Search for {}{}", code(&text("pattern")), within()),
            "search",
        ),
        "glob" => (
            format!("Find files matching {}", code(&text("pattern"))),
            "search",
        ),
        WEB_FETCH => (format!("Read {}", text("url")), "fetch"),
        "write_file" => (format!("Write {}", text("path")), "edit"),
        "edit_file" => (format!("Edit {}", text("path")), "edit"),
        "git_status" => ("Show git status".into(), "read"),
        "git_diff" => ("Show git diff".into(), "read"),
        "git_commit" => (format!("Commit: {}", text("message")), "execute"),
        "shell" => (code(&text("command")), "execute"),
        "background_command" => ("Check a background command".into(), "execute"),
        "load_skill" => match text("name") {
            name if name.is_empty() => (format!("Look for skills: {}", text("query")), "read"),
            name => (format!("Load skill {name}"), "read"),
        },
        "mcp_discover" => ("Look for MCP tools".into(), "search"),
        "mcp_execute" => match text("saved") {
            name if name.is_empty() => ("Run a script with MCP tools".into(), "execute"),
            name => (format!("Run the saved script {name}"), "execute"),
        },
        "delegate" => (
            format!("Delegate to {}", text("agent")).trim_end().into(),
            "other",
        ),
        plan::HAND_IN => (format!("Hand in {}", text("spec")), "other"),
        plan::FINISH => (format!("Check {}", text("task")), "execute"),
        "ask_user" => (format!("Ask: {}", text("question")), "other"),
        // `server.tool` of an MCP server, or a tool without a line above.
        other => (shown_tool(other).replace('_', " "), "other"),
    }
}

/// The first line, not longer than a title may be.
fn one_line(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    let cut = line.char_indices().nth(120).map(|(at, _)| at);
    match cut {
        Some(at) => format!("{}…", &line[..at]),
        None if line.len() < text.trim().len() => format!("{line} …"),
        None => line.to_owned(),
    }
}

fn code(text: &str) -> String {
    if text.is_empty() || text.contains('`') {
        text.to_owned()
    } else {
        format!("`{text}`")
    }
}

/// The path of a tool, which starts at the folder, as an absolute one.
fn place(path: &str, cwd: &Path) -> Option<PathBuf> {
    let joined = fs_safety::normalize_absolute(&cwd.join(path.trim_start_matches('/')));
    joined.starts_with(cwd).then_some(joined)
}

/// `value` without known secrets.
fn redacted(value: &Value) -> Value {
    match value {
        Value::String(text) => json!(agentos_core::secrets::redact(text)),
        Value::Array(items) => items.iter().map(redacted).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| (name.clone(), redacted(value)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// `text` in a code block that nothing in it can end.
pub fn fenced(text: &str, language: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    format!(
        "{fence}{language}\n{}\n{fence}",
        text.trim_end_matches('\n')
    )
}

fn content(text: &str) -> Value {
    json!({ "type": "content", "content": text_block(text) })
}

/// What the person must be able to read before they allow a call, when the
/// title does not show all of it.
pub fn details(tool: &str, input: &Value) -> Option<Value> {
    let text = match tool {
        "shell" => {
            let command = input["command"].as_str()?;
            if one_line(command) == command {
                return None;
            }
            fenced(&agentos_core::secrets::redact(command), "sh")
        }
        "write_file" | "edit_file" => return None,
        _ => {
            let input = serde_json::to_string_pretty(&redacted(input)).ok()?;
            fenced(&input, "json")
        }
    };
    Some(content(&text))
}

pub fn note(text: &str) -> Value {
    content(text)
}

/// Where `agentos code` finds what an editor has no field for.
pub const AUTOMATIC: &str = "agentos.dev/automatic";

/// A call that an extension makes by itself, when it starts and when it
/// ends.
pub fn automatic(
    id: &str,
    tool: &str,
    about: &str,
    input: &Value,
    outcome: Option<&AutomaticOutcome>,
) -> Value {
    let about = agentos_core::secrets::redact_owned(chat_text::automatic(about, outcome));
    let problem = matches!(outcome, Some(AutomaticOutcome::Said { problem: true, .. }));
    let mut out = json!({
        "sessionUpdate": if outcome.is_some() { "tool_call_update" } else { "tool_call" },
        "toolCallId": id,
        "title": format!("{tool}: {about}"),
        "status": match outcome {
            None => "in_progress",
            Some(AutomaticOutcome::Failed { .. }) => "failed",
            Some(_) => "completed",
        },
        "_meta": { AUTOMATIC: { "about": about, "problem": problem } },
    });
    match outcome {
        None => {
            out["name"] = json!(tool);
            out["kind"] = json!("other");
            out["rawInput"] = redacted(input);
        }
        Some(AutomaticOutcome::Said { text, .. }) => {
            out["content"] = json!([content(&fenced(text, ""))]);
        }
        Some(AutomaticOutcome::Failed { why }) => out["content"] = json!([content(why)]),
        Some(AutomaticOutcome::Clean) => {}
    }
    out
}

/// The update of a call that ended with the result `text`.
pub fn ended(id: &str, tool: &str, text: &str, is_error: bool, change: Option<Value>) -> Value {
    let mut shown = Vec::new();
    let has_change = change.is_some();
    shown.extend(change);
    // The change says it all when it went well.
    if is_error || !has_change {
        let text = match is_error && !text.contains('\n') {
            // A sentence that says why.
            true => text.to_owned(),
            false => result_text(tool, text),
        };
        if !text.is_empty() {
            shown.push(content(&text));
        }
    }
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": id,
        "status": if is_error { "failed" } else { "completed" },
        "content": shown,
    })
}

fn result_text(tool: &str, text: &str) -> String {
    let (kept, cut) = agentos_tools::trunc::truncate_text(text, MAX_SHOWN);
    let kept = if cut {
        format!("{kept}\n[the rest is not shown]")
    } else {
        kept.to_string()
    };
    match tool {
        "shell" => fenced(&command_output(&kept), ""),
        "delegate" | "ask_user" | "load_skill" => kept,
        _ if kept.trim().is_empty() => String::new(),
        _ => fenced(&kept, ""),
    }
}

/// The output of a command without the labels that are for the model.
fn command_output(text: &str) -> String {
    let Some((head, rest)) = text.split_once("\nstdout:\n") else {
        return text.to_owned();
    };
    let Some((out, err)) = rest.rsplit_once("\nstderr:\n") else {
        return text.to_owned();
    };
    let head = Some(head).filter(|head| *head != "exit_code: 0");
    let parts = [Some(out), Some(err), head];
    let shown: Vec<_> = parts
        .into_iter()
        .flatten()
        .map(|part| part.trim_end_matches('\n'))
        .filter(|part| !part.is_empty())
        .collect();
    if shown.is_empty() {
        return "(no output)".into();
    }
    shown.join("\n")
}

/// The change of a file tool, as far as its input tells it.
pub fn change_in_input(tool: &str, input: &Value, cwd: &Path) -> Option<Value> {
    let path = place(input["path"].as_str()?, cwd)?;
    let (old, new) = match tool {
        "write_file" => (None, input["content"].as_str()?),
        "edit_file" => (
            Some(input["old_string"].as_str()?),
            input["new_string"].as_str()?,
        ),
        _ => return None,
    };
    Some(diff(&path, old, new))
}

fn diff(path: &Path, old: Option<&str>, new: &str) -> Value {
    json!({
        "type": "diff",
        "path": path,
        "oldText": old.map(agentos_core::secrets::redact),
        "newText": agentos_core::secrets::redact(new),
    })
}

/// A change that is about to happen: the diff and its first line.
pub struct Change {
    pub diff: Value,
    pub line: Option<usize>,
}

/// The change a file tool is about to make, with the whole file. Nothing for
/// a file the tools may not touch: its text must not show up either. `host`
/// can have text that is not saved.
pub async fn change(
    tool: &str,
    input: &Value,
    root: &Path,
    cwd: &Path,
    host: Option<&Arc<dyn HostFiles>>,
) -> Option<Change> {
    if !matches!(tool, "write_file" | "edit_file") {
        return None;
    }
    let requested = input["path"].as_str()?;
    let shown = place(requested, cwd)?;
    let on_disk = place(requested, root)?;
    let by_input = |line| change_in_input(tool, input, cwd).map(|diff| Change { diff, line });
    if fs_safety::is_protected_in(root, &on_disk) {
        return None;
    }
    if tokio::fs::symlink_metadata(&on_disk).await.is_err() {
        return by_input(None);
    }
    let real = fs_safety::resolve_in_workspace(root, requested).ok()?;
    // Through a link, too.
    if fs_safety::is_protected_in(root, &real) {
        return None;
    }
    let unsaved = match host {
        Some(host) => host.read(&real).await.ok()?,
        None => None,
    };
    let old = match unsaved {
        Some(text) => text,
        None => String::from_utf8(tokio::fs::read(&real).await.ok()?).ok()?,
    };
    if old.len() > MAX_WHOLE_FILE {
        return by_input(None);
    }
    let new = match tool {
        "write_file" => input["content"].as_str()?.to_owned(),
        _ => {
            let (from, to) = (input["old_string"].as_str()?, input["new_string"].as_str()?);
            if from.is_empty() || !old.contains(from) {
                return by_input(None);
            }
            if input["replace_all"] == true {
                old.replace(from, to)
            } else {
                old.replacen(from, to, 1)
            }
        }
    };
    let same = old
        .lines()
        .zip(new.lines())
        .take_while(|(old, new)| old == new)
        .count();
    Some(Change {
        diff: diff(&shown, Some(&old), &new),
        line: Some(same + 1),
    })
}

/// The task list as plan entries, when this is a call of that tool.
pub fn plan(tool: &str, input: &Value) -> Option<Value> {
    if tool != TASK_LIST {
        return None;
    }
    // Only a list the tool itself would take.
    agentos_tools::task_list::as_text(input)?;
    let entries = input["tasks"].as_array()?.iter().map(|task| {
        let status = match task["status"].as_str() {
            Some("done") => "completed",
            Some("in_progress") => "in_progress",
            _ => "pending",
        };
        json!({ "content": task["title"], "priority": "medium", "status": status })
    });
    Some(entries.collect())
}

pub fn plan_update(entries: &Value, by_id: bool) -> Value {
    if by_id {
        json!({
            "sessionUpdate": "plan_update",
            "plan": { "type": "items", "planId": "tasks", "entries": entries },
        })
    } else {
        json!({ "sessionUpdate": "plan", "entries": entries })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: acp-server.R-011
    #[test]
    fn a_title_says_what_the_call_does() {
        let title = |tool: &str, input: Value| title_and_kind(tool, &input);
        assert_eq!(
            title("read_file", json!({ "path": "src/a.rs" })),
            ("Read src/a.rs".into(), "read")
        );
        assert_eq!(
            title("shell", json!({ "command": "cargo test\nrm x" })),
            ("`cargo test …`".into(), "execute")
        );
        assert_eq!(
            title("grep", json!({ "pattern": "fn main", "path": "src" })).0,
            "Search for `fn main` in src"
        );
    }

    #[test]
    fn a_command_that_the_title_cuts_is_shown_in_full() {
        assert!(details("shell", &json!({ "command": "ls" })).is_none());
        let shown = details("shell", &json!({ "command": "ls\nrm -rf x" })).unwrap();
        assert!(
            shown["content"]["text"]
                .as_str()
                .unwrap()
                .contains("rm -rf x")
        );
    }

    #[test]
    fn output_is_shown_without_labels_and_cannot_end_its_block() {
        let shown = |text: &str| command_output(text);
        assert_eq!(shown("exit_code: 0\nstdout:\nhi\n\nstderr:\n"), "hi");
        assert_eq!(shown("exit_code: 0\nstdout:\n\nstderr:\n"), "(no output)");
        assert_eq!(
            shown("command failed with exit code 2\nstdout:\na\nstderr:\nb"),
            "a\nb\ncommand failed with exit code 2"
        );
        assert_eq!(fenced("a ```` b", ""), "`````\na ```` b\n`````");
    }

    #[tokio::test]
    async fn a_change_shows_the_whole_file_but_never_a_protected_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(root.join(".env"), "KEY=1\n").unwrap();
        let edit = |path: &str| json!({ "path": path, "old_string": "two", "new_string": "2" });
        let shown = async |path: &str| {
            change("edit_file", &edit(path), &root, Path::new("/seen"), None).await
        };
        let a = shown("a.txt").await.unwrap();
        assert_eq!(a.line, Some(2));
        assert_eq!(a.diff["path"], "/seen/a.txt");
        assert_eq!(a.diff["newText"], "one\n2\n");
        assert!(shown(".env").await.is_none());
        assert!(shown("../a.txt").await.is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join(".env"), root.join("b.txt")).unwrap();
            assert!(shown("b.txt").await.is_none());
        }
    }
}
