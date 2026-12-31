//! Tools as a hook written for Claude Code knows them: their names, inputs
//! and results.

use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};

/// A field of a tool here, the one of Claude Code, and how the value goes
/// there and back.
type Field = (&'static str, &'static str, Kind);

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Same,
    /// Absolute there, from the project's folder here.
    Path,
    /// Milliseconds there, seconds here.
    Time,
}
use Kind::{Path as InFolder, Same, Time};

/// Our tool, the one of Claude Code, and the fields that both have.
const PAIRS: &[(&str, &str, &[Field])] = &[
    (
        "shell",
        "Bash",
        &[
            ("command", "command", Same),
            ("timeout_secs", "timeout", Time),
            ("background", "run_in_background", Same),
            ("about", "description", Same),
        ],
    ),
    (
        "edit_file",
        "Edit",
        &[
            ("path", "file_path", InFolder),
            ("old_string", "old_string", Same),
            ("new_string", "new_string", Same),
            ("replace_all", "replace_all", Same),
        ],
    ),
    (
        "write_file",
        "Write",
        &[
            ("path", "file_path", InFolder),
            ("content", "content", Same),
        ],
    ),
    ("read_file", "Read", &[("path", "file_path", InFolder)]),
    ("glob", "Glob", &[("pattern", "pattern", Same)]),
    ("web_fetch", "WebFetch", &[("url", "url", Same)]),
    (
        "grep",
        "Grep",
        &[
            ("pattern", "pattern", Same),
            ("path", "path", InFolder),
            ("ignore_case", "-i", Same),
            ("max_matches", "head_limit", Same),
        ],
    ),
];

/// The name in Claude Code, for a tool that it has too.
pub fn in_claude(tool: &str) -> Option<&'static str> {
    let pair = PAIRS.iter().find(|(ours, ..)| *ours == tool);
    pair.map(|(_, theirs, _)| *theirs)
}

fn fields(tool: &str) -> &'static [Field] {
    let pair = PAIRS.iter().find(|(ours, ..)| *ours == tool);
    pair.map_or(&[], |(.., fields)| *fields)
}

/// `tool` as `mcp__<server>__<tool>`, when it is one of these servers.
pub fn of_server(tool: &str, servers: &[String]) -> Option<String> {
    let rest = tool.strip_prefix("mcp_")?;
    let known = servers.iter().filter_map(|server| {
        let name = rest.strip_prefix(server.as_str())?.strip_prefix('_')?;
        Some((server, name))
    });
    // `a_b` and `a` can both begin it.
    let (server, name) = known.max_by_key(|(server, _)| server.len())?;
    Some(format!("mcp__{server}__{name}"))
}

/// `path`, which counts from `folder`, without `.` and `..`.
pub fn absolute(path: &str, folder: &Path) -> PathBuf {
    let path = Path::new(path);
    let whole = match path.starts_with(folder) {
        true => path.to_path_buf(),
        // Tools count an absolute path from the folder too.
        false => folder.join(path.strip_prefix("/").unwrap_or(path)),
    };
    let mut clean = PathBuf::new();
    for part in whole.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            part => clean.push(part),
        }
    }
    clean
}

/// `path` as our tools take it.
fn from_folder(path: &str, folder: &Path) -> String {
    let given = Path::new(path);
    if given.is_relative() {
        return path.to_owned();
    }
    let inside = given.strip_prefix(folder).ok().map(Path::to_path_buf);
    let inside = inside.or_else(|| {
        let folder = folder.canonicalize().ok()?;
        Some(given.strip_prefix(folder).ok()?.to_path_buf())
    });
    match inside {
        Some(inside) if inside.as_os_str().is_empty() => ".".into(),
        Some(inside) => inside.display().to_string(),
        // The tools would look for it in the folder. This they refuse.
        None => format!("..{path}"),
    }
}

/// The input of `tool` as Claude Code has it. Fields that only we have stay.
pub fn input_there(tool: &str, input: &Value, folder: &Path) -> Value {
    let Value::Object(given) = input else {
        return input.clone();
    };
    let mut out = Map::new();
    for (name, value) in given {
        let field = fields(tool).iter().find(|(ours, ..)| ours == name);
        let (name, value) = match field {
            None => (name.as_str(), value.clone()),
            Some((_, theirs, Same)) => (*theirs, value.clone()),
            Some((_, theirs, InFolder)) => {
                let path = value.as_str().map(|path| absolute(path, folder));
                let path = path.map(|path| json!(path.display().to_string()));
                (*theirs, path.unwrap_or_else(|| value.clone()))
            }
            Some((_, theirs, Time)) => {
                let time = value.as_u64().map(|seconds| json!(seconds * 1000));
                (*theirs, time.unwrap_or_else(|| value.clone()))
            }
        };
        out.insert(name.to_owned(), value);
    }
    Value::Object(out)
}

/// What a hook made of the input, as `tool` takes it. `before` is what the
/// model gave: a field that only we have stays when the hook leaves it out.
pub fn input_here(tool: &str, updated: Value, before: &Value, folder: &Path) -> Value {
    let fields = fields(tool);
    let Value::Object(updated) = updated else {
        return updated;
    };
    if fields.is_empty() {
        return Value::Object(updated);
    }
    let mut out = Map::new();
    for (name, value) in updated {
        let field = fields.iter().find(|(_, theirs, _)| *theirs == name);
        let (name, value) = match field {
            // Of Claude Code, and no tool here reads it.
            None if name == "description" => continue,
            None => (name.as_str(), value),
            Some((ours, _, Same)) => (*ours, value),
            Some((ours, _, InFolder)) => {
                let path = value.as_str().map(|path| json!(from_folder(path, folder)));
                (*ours, path.unwrap_or(value))
            }
            Some((ours, _, Time)) => {
                let time = value.as_f64().map(|ms| json!((ms / 1000.0).ceil() as u64));
                (*ours, time.unwrap_or(value))
            }
        };
        out.insert(name.to_owned(), value);
    }
    for (name, value) in before.as_object().into_iter().flatten() {
        if !fields.iter().any(|(ours, ..)| ours == name) {
            out.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    Value::Object(out)
}

/// The two streams in the result of a command.
fn streams(text: &str) -> Option<(&str, &str)> {
    let (_, printed) = text.split_once("stdout:\n")?;
    printed.split_once("\nstderr:\n")
}

/// `tool_response` of a call that worked.
pub fn response(tool: &str, input_there: &Value, result: &str) -> Value {
    match tool {
        "shell" => {
            let (stdout, stderr) = streams(result).unwrap_or((result, ""));
            json!({ "stdout": stdout, "stderr": stderr, "interrupted": false, "isImage": false })
        }
        "edit_file" | "write_file" => json!({ "filePath": input_there["file_path"] }),
        _ => json!(result),
    }
}

/// `error` of a call that failed.
pub fn error(tool: &str, error: &str) -> String {
    let code = error.split_once("exit code ").map(|(_, rest)| rest);
    let code = code.and_then(|rest| rest.split_once('\n'));
    match (tool, code, streams(error)) {
        ("shell", Some((code, _)), Some((stdout, stderr))) => {
            let printed = [stdout.trim_end(), stderr.trim_end()];
            let printed: Vec<&str> = printed.into_iter().filter(|s| !s.is_empty()).collect();
            format!("Exit code {code}\n{}", printed.join("\n"))
        }
        _ => error.to_owned(),
    }
}

/// What a hook gives in place of a result, as the model reads it here.
pub fn result_here(tool: &str, given: &Value) -> String {
    let text = |name: &str| given[name].as_str();
    match given {
        Value::String(text) => text.clone(),
        Value::Array(blocks) if blocks.iter().all(|block| block["text"].is_string()) => {
            let texts = blocks.iter().filter_map(|block| block["text"].as_str());
            texts.collect::<Vec<_>>().join("\n")
        }
        Value::Object(_) if tool == "shell" && text("stdout").is_some() => format!(
            "exit_code: 0\nstdout:\n{}\nstderr:\n{}",
            text("stdout").unwrap_or_default(),
            text("stderr").unwrap_or_default()
        ),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: hooks.R-007
    // spec: hooks.R-011
    #[test]
    fn an_input_goes_there_and_comes_back() {
        let folder = Path::new("/work/app");
        let given = json!({ "path": "src/./x/../a.rs", "content": "a", "allow_overwrite": true });
        let there = input_there("write_file", &given, folder);
        assert_eq!(there["file_path"], "/work/app/src/a.rs");
        assert_eq!(there["content"], "a");

        let updated = json!({ "file_path": "/work/app/src/b.rs", "content": "b" });
        assert_eq!(
            input_here("write_file", updated, &given, folder),
            json!({ "path": "src/b.rs", "content": "b", "allow_overwrite": true })
        );
        let outside = json!({ "file_path": "/etc/hosts", "content": "b" });
        let outside = input_here("write_file", outside, &given, folder);
        assert_eq!(outside["path"], "../etc/hosts");

        let given = json!({ "command": "make", "timeout_secs": 5, "cwd": "web" });
        let there = input_there("shell", &given, folder);
        assert_eq!(there["timeout"], 5000);
        let updated = json!({ "command": "make -j", "description": "Build", "timeout": 1500 });
        assert_eq!(
            input_here("shell", updated, &given, folder),
            json!({ "command": "make -j", "about": "Build", "timeout_secs": 2, "cwd": "web" })
        );
        let mcp = json!({ "path": "a" });
        assert_eq!(input_there("mcp__x__y", &mcp, folder), mcp);
    }

    // spec: hooks.R-006
    #[test]
    fn the_tool_of_a_server_has_the_name_of_claude_code() {
        let servers = ["code".to_owned(), "code_os".to_owned()];
        let named = |tool| of_server(tool, &servers);
        assert_eq!(named("mcp_code_refs").as_deref(), Some("mcp__code__refs"));
        assert_eq!(
            named("mcp_code_os_get_x").as_deref(),
            Some("mcp__code_os__get_x")
        );
        assert_eq!(named("mcp_execute"), None);
        assert_eq!(named("shell"), None);
    }

    #[test]
    fn a_result_has_the_form_of_claude_code() {
        let result = "exit_code: 0\nstdout:\nhi\n\nstderr:\nwarn";
        let there = response("shell", &json!({}), result);
        assert_eq!(there["stdout"], "hi\n");
        assert_eq!(there["stderr"], "warn");
        assert_eq!(result_here("shell", &there), result);
        let failed = "tool failed: command failed with exit code 2\nstdout:\na\n\nstderr:\nb\n";
        assert_eq!(error("shell", failed), "Exit code 2\na\nb");
        assert_eq!(error("grep", "no such path"), "no such path");
        let blocks = json!([{ "type": "text", "text": "x" }]);
        assert_eq!(result_here("mcp__a__b", &blocks), "x");
    }
}
