//! Plan mode: the model writes a spec with tasks, the person approves it,
//! and a task counts as done only when a check has passed (`specs/plan-mode.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use agentos::hooks::run_program;
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use super::describe;
use super::records::{Records, write_private};
use super::rpc::lock;
use super::session::{Mode, Session};

/// Hands the spec to the person.
pub const HAND_IN: &str = "hand_in_plan";
/// Asks for the check that ticks a task.
pub const FINISH: &str = "finish_task";
/// The row that shows the spec.
pub const PLAN: &str = "plan";
/// The kind of a card with several ways to go on, in the protocol's words.
pub const SWITCH_MODE: &str = "switch_mode";

/// So long the tests of a spec may take.
const CHECK_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Longest text of a failed check for the model, in bytes.
const MOST_OUTPUT: usize = 6000;

/// What the model is told while plan mode is on.
pub const NOTE: &str = "Plan mode is on: read and search, and write nothing but the spec of the \
    plan, `specs/<name>.md`. Every other change is refused. This holds until `hand_in_plan` \
    answers that the person approved.\n\
    When the person asks for work, plan it: look at the code first, then write the spec with a \
    `# title`, one paragraph on what it is for, a Mermaid diagram of how it works, a section \
    `## Requirements` with lines like `- R-001: 5 wrong passwords in a row lock the user.` (one \
    behavior that a test can prove, each), and a section `## Tasks` with lines like \
    `- [ ] T-001: Count the wrong passwords. (R-001, R-002)`, in the order of the work, each with \
    the requirements that it fulfills. Every requirement needs a task. Then call `hand_in_plan`; \
    the person sees the whole spec there, so do not repeat it. A question that needs no plan is \
    answered as usual.";

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: String,
    pub text: String,
    pub done: bool,
    /// The requirements that it fulfills.
    pub fulfills: Vec<String>,
    /// Its line in the file, from 0.
    line: usize,
}

/// What a spec says, as far as plan mode needs it.
#[derive(Debug, Default, PartialEq)]
pub struct Spec {
    pub title: String,
    /// Id and text, with the lines that belong to it.
    pub requirements: Vec<(String, String)>,
    /// Requirements that a diagram or an API block marks, such as `ST-001`.
    marked: BTreeSet<String>,
    pub tasks: Vec<Task>,
}

fn is_id(word: &str, kinds: &[&str]) -> bool {
    word.split_once('-').is_some_and(|(kind, number)| {
        kinds.contains(&kind)
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// `R-001: text` as id and text.
fn item<'a>(text: &'a str, kind: &str) -> Option<(&'a str, &'a str)> {
    let (id, text) = text.split_once(':')?;
    is_id(id, &[kind]).then(|| (id, text.trim()))
}

/// The ids in the brackets at the end of a task.
fn fulfills(text: &str) -> Vec<String> {
    let text = text.trim_end_matches(['.', ' ']);
    let inside = text
        .strip_suffix(')')
        .and_then(|text| Some(text.rsplit_once('(')?.1));
    let ids = inside.unwrap_or_default().split([',', ' ']);
    let ids: Vec<&str> = ids.filter(|id| !id.is_empty()).collect();
    match ids
        .iter()
        .all(|id| is_id(id, &["R", "ST", "FL", "IN", "API"]))
    {
        true => ids.into_iter().map(str::to_owned).collect(),
        false => Vec::new(),
    }
}

impl Spec {
    pub fn read(text: &str) -> Self {
        enum Open {
            Requirement,
            Task,
        }
        let mut spec = Self::default();
        let (mut fenced, mut open) = (false, None);
        for (number, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("```") {
                (fenced, open) = (!fenced, None);
            } else if fenced {
                let words = trimmed.split(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                if trimmed.contains("%%") || trimmed.contains('#') {
                    let marks = words.filter(|word| is_id(word, &["ST", "FL", "IN", "API"]));
                    spec.marked.extend(marks.map(str::to_owned));
                }
            } else if line.starts_with([' ', '\t']) && !trimmed.is_empty() {
                let text = match open {
                    Some(Open::Requirement) => spec.requirements.last_mut().map(|(_, text)| text),
                    Some(Open::Task) => spec.tasks.last_mut().map(|task| &mut task.text),
                    None => None,
                };
                if let Some(text) = text {
                    text.push(' ');
                    text.push_str(trimmed);
                }
            } else if !trimmed.is_empty() {
                open = None;
                if let Some(title) = line.strip_prefix("# ").filter(|_| spec.title.is_empty()) {
                    spec.title = title.trim().to_owned();
                }
                let Some(rest) = line.strip_prefix("- ") else {
                    continue;
                };
                let done = ["[x] ", "[X] "].iter().find_map(|m| rest.strip_prefix(m));
                if let Some((id, text)) = item(rest, "R") {
                    spec.requirements.push((id.to_owned(), text.to_owned()));
                    open = Some(Open::Requirement);
                } else if let Some((id, text)) = done
                    .or_else(|| rest.strip_prefix("[ ] "))
                    .and_then(|rest| item(rest, "T"))
                {
                    spec.tasks.push(Task {
                        id: id.to_owned(),
                        text: text.to_owned(),
                        done: done.is_some(),
                        fulfills: Vec::new(),
                        line: number,
                    });
                    open = Some(Open::Task);
                }
            }
        }
        for task in &mut spec.tasks {
            task.fulfills = fulfills(&task.text);
        }
        spec
    }

    /// What must be right before the person sees it.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.requirements.is_empty() {
            problems.push("there is no requirement, such as `- R-001: ...`".to_owned());
        }
        if self.tasks.is_empty() {
            problems.push("there is no task, such as `- [ ] T-001: ... (R-001)`".to_owned());
        }
        let ids = self.requirements.iter().map(|(id, _)| id);
        let mut seen = BTreeSet::new();
        for id in ids.chain(self.tasks.iter().map(|task| &task.id)) {
            if !seen.insert(id) {
                problems.push(format!("{id} is there twice"));
            }
        }
        for task in &self.tasks {
            if task.fulfills.is_empty() {
                let id = &task.id;
                problems.push(format!(
                    "{id} does not end with the requirements that it fulfills, such as `(R-001)`"
                ));
            }
            for id in &task.fulfills {
                if !self.marked.contains(id) && self.requirement(id).is_none() {
                    problems.push(format!("{} names {id}, which does not exist", task.id));
                }
            }
        }
        for (id, _) in &self.requirements {
            if !self.tasks.iter().any(|task| task.fulfills.contains(id)) {
                problems.push(format!("{id} has no task"));
            }
        }
        problems
    }

    fn requirement(&self, id: &str) -> Option<&str> {
        let mut all = self.requirements.iter();
        all.find(|(known, _)| known == id)
            .map(|(_, text)| text.as_str())
    }

    /// What a tick of `task` stands for: it no longer counts when this
    /// changes.
    fn meaning(&self, task: &Task) -> String {
        let requirements = task.fulfills.iter().map(|id| {
            let text = self.requirement(id).unwrap_or_default();
            format!("\n{id}: {text}")
        });
        requirements.collect()
    }

    fn done(&self) -> usize {
        self.tasks.iter().filter(|task| task.done).count()
    }

    fn next(&self) -> Option<&Task> {
        self.tasks.iter().find(|task| !task.done)
    }

    /// The tasks as the plan of the protocol.
    fn entries(&self) -> Value {
        let next = self.next().map(|task| &task.id);
        let entries = self.tasks.iter().map(|task| {
            let status = match (task.done, Some(&task.id) == next) {
                (true, _) => "completed",
                (_, true) => "in_progress",
                _ => "pending",
            };
            let text = task
                .text
                .rsplit_once('(')
                .map_or(&*task.text, |(text, _)| text);
            json!({
                "content": format!("{} {}", task.id, text.trim()),
                "priority": "medium", "status": status,
            })
        });
        entries.collect()
    }
}

/// `text` with the boxes of these tasks ticked or not.
fn tick(text: &str, tasks: &[(&Task, bool)]) -> String {
    let lines = text.split_inclusive('\n').enumerate().map(|(at, line)| {
        match tasks.iter().find(|(task, _)| task.line == at) {
            Some((_, true)) => line.replacen("- [ ]", "- [x]", 1),
            Some((_, false)) => line
                .replacen("- [x]", "- [ ]", 1)
                .replacen("- [X]", "- [ ]", 1),
            None => line.to_owned(),
        }
    });
    lines.collect()
}

/// Held while ticks and their proofs change, because calls of the model end
/// beside the check of a task.
static TICKS: Mutex<()> = Mutex::new(());

/// The approved plan of a folder. Kept outside the folder, where the model
/// does not write.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Approved {
    /// The spec, named from the folder.
    spec: String,
    /// The tasks that a check or the person ticked, and what the tick stood
    /// for.
    proven: BTreeMap<String, String>,
}

impl Approved {
    fn file(root: &Path) -> Option<PathBuf> {
        Records::open().plan(root)
    }

    fn of(root: &Path) -> Option<Self> {
        let bytes = std::fs::read(Self::file(root)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn save(&self, root: &Path) -> Result<(), String> {
        let file = Self::file(root).ok_or("there is no home folder to keep the plan in")?;
        let bytes = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        write_private(&file, &bytes).map_err(|error| format!("the plan was not kept: {error}"))
    }

    /// Unticks what nothing proves any more. With `trust` a tick without a
    /// proof is the person's own and counts.
    fn settle(&mut self, root: &Path, trust: bool) -> Result<(Spec, Vec<String>), String> {
        let file = root.join(&self.spec);
        let text = std::fs::read_to_string(&file)
            .map_err(|error| format!("{} cannot be read: {error}", self.spec))?;
        let spec = Spec::read(&text);
        let before = self.proven.clone();
        let mut wrong = Vec::new();
        for task in &spec.tasks {
            let means = spec.meaning(task);
            let proof = self.proven.get(&task.id);
            if task.done && proof.is_none() && trust {
                self.proven.insert(task.id.clone(), means);
            } else if task.done && proof != Some(&means) {
                self.proven.remove(&task.id);
                wrong.push((task, false));
            } else if !task.done {
                self.proven.remove(&task.id);
            }
        }
        let names = wrong.iter().map(|(task, _)| task.id.clone()).collect();
        let spec = match wrong.is_empty() {
            true => spec,
            false => {
                let text = tick(&text, &wrong);
                std::fs::write(&file, &text)
                    .map_err(|error| format!("{} cannot be written: {error}", self.spec))?;
                Spec::read(&text)
            }
        };
        if self.proven != before {
            self.save(root)?;
        }
        Ok((spec, names))
    }
}

/// Whether `path` names a spec of the folder: `specs/<name>.md`, itself and
/// not a link to something else.
pub fn is_spec(path: &str, root: &Path) -> bool {
    let path = Path::new(path);
    let inside = match path.is_absolute() {
        true => path.strip_prefix(root),
        false => Ok(path.strip_prefix(".").unwrap_or(path)),
    };
    let Ok(inside) = inside else {
        return false;
    };
    let parts: Vec<Component> = inside.components().collect();
    let [Component::Normal(folder), Component::Normal(_)] = parts[..] else {
        return false;
    };
    let is_link = |path: &Path| path.symlink_metadata().is_ok_and(|meta| meta.is_symlink());
    folder == "specs"
        && inside.extension().is_some_and(|kind| kind == "md")
        && !is_link(&root.join("specs"))
        && !is_link(&root.join(inside))
}

/// Whether this call writes a spec and nothing else.
pub fn writes_spec(tool: &str, input: &Value, root: &Path) -> bool {
    matches!(tool, "write_file" | "edit_file")
        && input["path"]
            .as_str()
            .is_some_and(|path| is_spec(path, root))
}

/// The end of `text`, where a check says what failed.
fn end_of(text: &str) -> &str {
    let text = text.trim();
    let mut start = text.len().saturating_sub(MOST_OUTPUT);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// SpecOS, when it is installed.
fn specos() -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|folder| folder.join("specos"))
        .find(|file| file.is_file())
}

/// Runs a program in the folder with what a command of the agent gets, and
/// no keys.
async fn run(mut command: Command, root: &Path) -> Result<agentos::hooks::Ran, String> {
    let kept = ["PATH", "HOME", "TMPDIR", "LANG", "SHELL", "TERM"];
    let kept = kept
        .iter()
        .filter_map(|name| Some((name, std::env::var_os(name)?)));
    command.env_clear().envs(kept).current_dir(root);
    command.stdin(Stdio::null());
    run_program(command, Value::Null, CHECK_LIMIT).await
}

/// What `specos lint` finds wrong.
async fn lint(specos: &Path, spec: &str, root: &Path) -> Result<Vec<String>, String> {
    let mut command = Command::new(specos);
    command.args(["lint", spec]);
    let ran = run(command, root).await?;
    match ran.code {
        Some(0) => Ok(Vec::new()),
        _ => Ok(vec![format!(
            "specos lint:\n{}",
            end_of(&format!("{}\n{}", ran.stdout, ran.stderr))
        )]),
    }
}

/// What `specos check --json` says about these requirements; `Err` says what
/// does not pass.
fn verdict(report: &str, spec: &str, ids: &[String]) -> Result<(), String> {
    let report: Value = serde_json::from_str(report)
        .map_err(|_| format!("`specos check` gave no report:\n{}", end_of(report)))?;
    let specs = report["specs"].as_array().into_iter().flatten();
    let found: Vec<&Value> = specs
        .filter(|one| one["path"] == spec)
        .filter_map(|one| one["requirements"].as_array())
        .flatten()
        .collect();
    let mut wrong = Vec::new();
    for id in ids {
        let one = found.iter().find(|one| one["id"] == id.as_str());
        match one.and_then(|one| one["status"].as_str()) {
            Some("pass") => {}
            Some("fail") => {
                let tests = one.map(|one| one["tests"].to_string()).unwrap_or_default();
                wrong.push(format!("{id} fails: {}", end_of(&tests)));
            }
            _ => {
                let name = spec.trim_start_matches("specs/").trim_end_matches(".md");
                wrong.push(format!(
                    "{id} has no test. Write one with the comment `spec: {name}.{id}` right above \
                     it."
                ));
            }
        }
    }
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(wrong.join("\n")),
    }
}

/// The session that the tools belong to, known once it is there.
pub type Mine = Arc<OnceLock<Weak<Session>>>;

pub fn tools(mine: &Mine) -> Vec<Arc<dyn Tool>> {
    let one = |field: &str, about: &str| {
        json!({
            "type": "object", "additionalProperties": false, "required": [field],
            "properties": { field: { "type": "string", "description": about } },
        })
    };
    vec![
        Arc::new(PlanTool {
            name: HAND_IN,
            about: "Shows the person the spec that you wrote in plan mode and waits: they approve \
                    it, or want changes. Only for plan mode, when the spec is complete.",
            schema: one("spec", "The spec, such as specs/login.md"),
            mine: mine.clone(),
        }),
        Arc::new(PlanTool {
            name: FINISH,
            about: "Checks a task of the approved plan and ticks it in the spec when the check \
                    passes. Call it when a task is done, one task at a time and in their order. \
                    Never tick a task in the file yourself: that is taken back.",
            schema: one("task", "The task, such as T-001"),
            mine: mine.clone(),
        }),
    ]
}

struct PlanTool {
    name: &'static str,
    about: &'static str,
    schema: Value,
    mine: Mine,
}

#[async_trait]
impl Tool for PlanTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.about
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    /// The check runs the tests of the project.
    fn side_effect(&self) -> SideEffect {
        match self.name {
            HAND_IN => SideEffect::ReadOnly,
            _ => SideEffect::ExternalProcess,
        }
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn waits_for_person(&self) -> bool {
        true
    }

    /// The person may come back to it much later; cancelling ends it.
    fn timeout(&self) -> Duration {
        Duration::from_secs(24 * 60 * 60)
    }

    async fn execute(&self, input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let session = self.mine.get().and_then(Weak::upgrade);
        let session = session.ok_or_else(|| ToolError::Execution("the session is gone".into()))?;
        let text = |key: &str| input[key].as_str().unwrap_or_default().trim();
        let done = match self.name {
            HAND_IN => hand_in(&session, text("spec")).await,
            _ => finish(&session, text("task")).await,
        };
        done.map(ToolOutput::text).map_err(ToolError::Execution)
    }
}

/// Asks with a card that has these answers, and returns the id of the chosen
/// one.
async fn ask(session: &Session, call: &Value, options: &Value) -> Option<String> {
    if let Some(hooks) = &session.hooks {
        hooks.asks(call["name"].as_str().unwrap_or_default());
    }
    let params = json!({ "sessionId": session.id, "toolCall": call, "options": options });
    let asked = session
        .client
        .request("session/request_permission", &params);
    let answer = asked.await.ok()?;
    let outcome = &answer["outcome"];
    let chosen = outcome["optionId"].as_str()?;
    (outcome["outcome"] == "selected").then(|| chosen.to_owned())
}

async fn hand_in(session: &Arc<Session>, spec: &str) -> Result<String, String> {
    if session.mode() != Mode::Plan {
        return Err("plan mode is off; only the person switches it on".into());
    }
    let root = &session.root;
    if !is_spec(spec, root) {
        return Err(format!("{spec:?} is not a spec, such as specs/login.md"));
    }
    let name = Path::new(spec)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let path = format!("specs/{name}");
    let text = std::fs::read_to_string(root.join(&path))
        .map_err(|error| format!("{path} cannot be read: {error}"))?;
    let plan = Spec::read(&text);
    let mut problems = plan.problems();
    let specos = specos();
    if let Some(specos) = specos.as_deref().filter(|_| problems.is_empty()) {
        problems = lint(specos, &path, root).await?;
    }
    if !problems.is_empty() {
        return Err(format!(
            "The person has not seen it yet. Correct {path} first:\n- {}",
            problems.join("\n- ")
        ));
    }

    // How each task will be checked is a part of what the person approves.
    let checked = match (&specos, &session.resolved.finish_check) {
        (Some(_), _) => "each task is checked with `specos check`".to_owned(),
        (None, Some(check)) => format!("each task is checked with `{check}`"),
        (None, None) => "you say when a task is done".to_owned(),
    };
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let about = format!(
        "{}, {}; {checked}",
        count(plan.requirements.len(), "requirement"),
        count(plan.tasks.len(), "task"),
    );
    let mut call = json!({
        "toolCallId": format!("plan-{}", uuid::Uuid::new_v4()),
        "name": PLAN,
        "title": format!("Plan: {}", if plan.title.is_empty() { &path } else { &plan.title }),
        "kind": SWITCH_MODE,
        "status": "pending",
        "rawInput": { "spec": path, "about": about },
        "content": [describe::note(&text)],
        "locations": [{ "path": session.cwd.join(&path) }],
    });
    let shown = |call: &Value, kind: &str| {
        let mut update = call.clone();
        update["sessionUpdate"] = json!(kind);
        session.update(&update);
    };
    shown(&call, "tool_call");
    let mut options: Vec<Value> = Mode::available(&session.resolved)
        .into_iter()
        .filter(|mode| *mode != Mode::Plan)
        .map(|mode| {
            let (kind, how) = match mode {
                Mode::Default => ("allow_once", "ask me before changes"),
                Mode::AcceptEdits => ("allow_always", "accept edits"),
                _ => ("allow_always", "auto mode"),
            };
            json!({ "optionId": mode.id(), "kind": kind, "name": format!("Approve, {how}") })
        })
        .collect();
    options.push(json!({
        "optionId": "change", "kind": "reject_once", "name": "Ask for changes",
    }));
    let chosen = ask(session, &call, &json!(options)).await;
    let mode = chosen
        .as_deref()
        .filter(|id| *id != Mode::Plan.id())
        .and_then(|id| Mode::find(id, &session.resolved));
    // Also without an approval the spec stays there to read.
    call["status"] = json!("completed");
    shown(&call, "tool_call_update");
    let Some(mode) = mode else {
        return Ok(match chosen.as_deref() {
            Some("change") => {
                "The person wants changes and will say which in their next message. \
                 Plan mode stays on. End your turn with one short question about what to change."
            }
            _ => "The person left the plan without an answer. Plan mode stays on. End your turn.",
        }
        .to_owned());
    };

    let plan = {
        let _ticks = lock(&TICKS);
        // Ticks from before count only with their proof.
        let mut approved = Approved::of(root)
            .filter(|before| before.spec == path)
            .unwrap_or_default();
        approved.spec = path.clone();
        approved.save(root)?;
        approved.settle(root, false)?.0
    };
    session
        .set("mode", mode.id())
        .map_err(|error| error.message)?;
    session.tell_mode();
    // The person has just read that the tasks are checked, and how.
    lock(&session.grants).insert(format!("tool:{FINISH}"));
    show_tasks(session, &plan);
    let tests = match specos {
        Some(_) => format!(
            " A requirement passes when a test names it in a comment right above it, such as \
             `spec: {}.R-001`, and that test passes.",
            path.trim_start_matches("specs/").trim_end_matches(".md")
        ),
        None => String::new(),
    };
    Ok(format!(
        "The person approved {path}. Plan mode is off, whatever a note above says. Work on the \
         tasks now, in their order, and call `finish_task` after each.{tests} The person sees the \
         tasks, so keep no `task_list`.{}",
        next_task(&plan)
    ))
}

fn next_task(plan: &Spec) -> String {
    match plan.next() {
        Some(task) => format!(" Next is {}: {}", task.id, task.text),
        None => " Every task is done. Tell the person in short what was built.".into(),
    }
}

fn show_tasks(session: &Session, plan: &Spec) {
    let by_id = session.abilities.plan_updates;
    session.update(&describe::plan_update(&plan.entries(), by_id));
}

async fn finish(session: &Arc<Session>, id: &str) -> Result<String, String> {
    if session.mode() == Mode::Plan {
        return Err("plan mode is on; hand in the plan first".into());
    }
    let root = &session.root;
    let (approved, plan) = {
        let _ticks = lock(&TICKS);
        let mut approved = Approved::of(root).ok_or("the person has approved no plan here")?;
        let (plan, _) = approved.settle(root, false)?;
        (approved, plan)
    };
    let task = plan.tasks.iter().find(|task| task.id == id);
    let task = task.ok_or_else(|| format!("{} has no task {id:?}", approved.spec))?;
    if task.done {
        return Ok(format!("{id} is done already.{}", next_task(&plan)));
    }
    if let Some(first) = plan.next().filter(|first| first.id != task.id) {
        return Err(format!("{} comes before {id}", first.id));
    }
    check(session, &approved.spec, task).await?;

    // The spec may have changed while the check ran.
    let means = plan.meaning(task);
    let plan = {
        let _ticks = lock(&TICKS);
        let mut approved = Approved::of(root)
            .filter(|now| now.spec == approved.spec)
            .ok_or("another plan was approved during the check")?;
        let file = root.join(&approved.spec);
        let text = std::fs::read_to_string(&file).map_err(|error| error.to_string())?;
        let now = Spec::read(&text);
        let same = now.tasks.iter().find(|now| now.id == id);
        let same = same
            .filter(|task| now.meaning(task) == means)
            .ok_or("the requirements of the task changed during the check; check it again")?;
        let text = tick(&text, &[(same, true)]);
        std::fs::write(&file, &text).map_err(|error| error.to_string())?;
        approved.proven.insert(id.to_owned(), means);
        approved.save(root)?;
        Spec::read(&text)
    };
    show_tasks(session, &plan);
    Ok(format!(
        "{id} is done and ticked in {}: {} of {}.{}",
        approved.spec,
        plan.done(),
        plan.tasks.len(),
        next_task(&plan)
    ))
}

/// Proves that `task` is done, or says what is missing.
async fn check(session: &Session, spec: &str, task: &Task) -> Result<(), String> {
    let not_done = |why: &str| format!("{} is not done yet.\n{why}", task.id);
    if let Some(specos) = specos() {
        let mut command = Command::new(specos);
        command.args(["check", spec, "--json"]);
        let ran = run(command, &session.root).await?;
        let report = match ran.stdout.trim() {
            "" => &ran.stderr,
            _ => &ran.stdout,
        };
        return verdict(report, spec, &task.fulfills).map_err(|why| not_done(&why));
    }
    if let Some(check) = &session.resolved.finish_check {
        let mut command = Command::new("sh");
        command.args(["-c", check]);
        let ran = run(command, &session.root).await?;
        return match ran.code {
            Some(0) => Ok(()),
            _ => {
                let said = format!("{}\n{}", ran.stdout, ran.stderr);
                Err(not_done(&format!("`{check}` fails:\n{}", end_of(&said))))
            }
        };
    }
    let call = json!({
        "toolCallId": format!("task-{}", uuid::Uuid::new_v4()),
        "name": FINISH,
        "title": format!("Is {} done?", task.id),
        "kind": SWITCH_MODE,
        "status": "pending",
        "rawInput": { "task": task.id, "about": task.text },
    });
    let options = json!([
        { "optionId": "done", "kind": "allow_once", "name": "Yes, it is done" },
        { "optionId": "open", "kind": "reject_once", "name": "No, not yet" },
    ]);
    match ask(session, &call, &options).await.as_deref() {
        Some("done") => Ok(()),
        _ => Err(not_done(
            "The person says so. Ask them what is missing and end your turn.",
        )),
    }
}

/// What the model is told at the start of a turn about the approved plan of
/// the folder. Ticks that are there now are the person's.
pub fn note(session: &Session) -> Option<String> {
    let _ticks = lock(&TICKS);
    let mut approved = Approved::of(&session.root)?;
    let (plan, _) = approved.settle(&session.root, true).ok()?;
    let next = plan.next()?;
    Some(format!(
        "The person approved the plan {}: {} of {} tasks are done, next is {}: {}\nWhen the \
         person wants it to go on, work on its tasks in their order and call `finish_task` after \
         each. Other requests come first.",
        approved.spec,
        plan.done(),
        plan.tasks.len(),
        next.id,
        next.text,
    ))
}

/// Takes back ticks that no check has made, after a call of the model.
pub fn settle(session: &Session) {
    if session.mode() == Mode::Plan {
        return;
    }
    let _ticks = lock(&TICKS);
    let Some(mut approved) = Approved::of(&session.root) else {
        return;
    };
    match approved.settle(&session.root, false) {
        Ok((plan, open)) if !open.is_empty() => {
            show_tasks(session, &plan);
            session.tell(
                "info",
                &format!("{} is open again", open.join(", ")),
                "Only a passing check ticks a task, and a changed requirement needs a new one.",
                false,
            );
        }
        Ok(_) => {}
        // A plan whose spec was removed is over.
        Err(why) => tracing::debug!(why, "the plan is not followed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "# Discount\n\n```mermaid\n%% ST-001\nA --> B\n- R-009: no\n```\n\n\
        ## Requirements\n\n- R-001: The discount is read\n  from the config.\n\
        \x20 - AC-001: Given 10, then 10.\n- R-002: It is taken off.\n\n## Tasks\n\n\
        - [x] T-001: Read it. (R-001)\n- [ ] T-002: Take it off\n  the total. (R-002, ST-001).\n";

    // spec: plan-mode.R-002
    #[test]
    fn a_spec_is_read_with_its_tasks() {
        let spec = Spec::read(SPEC);
        assert_eq!(spec.title, "Discount");
        assert_eq!(
            spec.requirement("R-001").unwrap(),
            "The discount is read from the config. - AC-001: Given 10, then 10."
        );
        assert_eq!(spec.requirements.len(), 2);
        let ids: Vec<_> = spec.tasks.iter().map(|t| (&*t.id, t.done)).collect();
        assert_eq!(ids, [("T-001", true), ("T-002", false)]);
        assert_eq!(spec.tasks[1].fulfills, ["R-002", "ST-001"]);
        assert_eq!(spec.problems(), [""; 0]);
        assert_eq!(spec.entries()[1]["content"], "T-002 Take it off the total.");
        assert_eq!(spec.entries()[1]["status"], "in_progress");
    }

    // spec: plan-mode.R-003
    #[test]
    fn a_spec_with_a_gap_is_not_handed_in() {
        let text = "- R-001: a\n- R-002: b\n- R-002: c\n- [ ] T-001: x (R-001, R-007)\n\
            - [ ] T-002: y (soon)\n";
        let problems = Spec::read(text).problems().join("\n");
        for wrong in [
            "R-002 is there twice",
            "T-001 names R-007, which does not exist",
            "T-002 does not end with the requirements",
            "R-002 has no task",
        ] {
            assert!(problems.contains(wrong), "{wrong}: {problems}");
        }
        let problems = Spec::read("just words").problems().join("\n");
        assert!(problems.contains("no requirement") && problems.contains("no task"));
    }

    #[test]
    fn only_the_box_of_a_task_changes() {
        let spec = Spec::read(SPEC);
        let text = tick(SPEC, &[(&spec.tasks[0], false), (&spec.tasks[1], true)]);
        assert_eq!(text.len(), SPEC.len());
        assert!(text.contains("- [ ] T-001: Read it.") && text.contains("- [x] T-002: Take"));
    }

    // spec: plan-mode.R-001
    #[test]
    fn plan_mode_writes_specs_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("specs")).unwrap();
        let absolute = root.join("specs/a.md").display().to_string();
        for good in ["specs/a.md", "./specs/a.md", &absolute] {
            assert!(is_spec(good, root), "{good}");
        }
        for bad in [
            "a.md",
            "specs/a.rs",
            "specs/deep/a.md",
            "specs/../a.md",
            "../specs/a.md",
            "/specs/a.md",
            "specs",
            "",
        ] {
            assert!(!is_spec(bad, root), "{bad}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("x.rs"), root.join("specs/link.md")).unwrap();
            assert!(!is_spec("specs/link.md", root));
        }
        let input = json!({ "path": "specs/a.md" });
        assert!(writes_spec("write_file", &input, root));
        assert!(!writes_spec("shell", &input, root));
    }

    // spec: plan-mode.R-009
    #[test]
    fn a_requirement_without_a_test_does_not_pass() {
        let report = json!({ "specs": [{ "path": "specs/a.md", "requirements": [
            { "id": "R-001", "status": "pass" },
            { "id": "R-002", "status": "no_test", "tests": [] },
            { "id": "R-003", "status": "fail", "tests": [{ "name": "t", "run": "want 1" }] },
        ] }] })
        .to_string();
        let ask = |ids: &[&str]| {
            let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
            verdict(&report, "specs/a.md", &ids)
        };
        assert_eq!(ask(&["R-001"]), Ok(()));
        assert!(
            ask(&["R-001", "R-002"])
                .unwrap_err()
                .contains("spec: a.R-002")
        );
        assert!(ask(&["R-003"]).unwrap_err().contains("want 1"));
        assert!(ask(&["R-004"]).is_err());
        assert!(
            verdict("no codeos", "specs/a.md", &[])
                .unwrap_err()
                .contains("no codeos")
        );
    }
}
