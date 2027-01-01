//! Hooks: commands of the person at this computer that run at fixed moments
//! of a session, in the format of Claude Code (`specs/hooks.md`).

mod filter;
mod names;
mod run;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use agentos_core::hooks::{HookEvent, HookNoteKind, HookOutcome, HookedCall, Hooks};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::config::{Config, HookEntry, HookGroup};
use filter::{Condition, Matcher};
use run::Speaker;

pub use run::is_allowed as is_terminal_sequence;
pub use run::{Ran, run as run_program};

const EVENTS: [&str; 9] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "Notification",
    "SessionEnd",
];

/// Hooks as they are written, by event.
pub type HookGroups = BTreeMap<String, Vec<HookGroup>>;

const PROJECT_DIR: &str = "${CLAUDE_PROJECT_DIR}";

#[derive(Debug, Clone)]
struct Hook {
    event: &'static str,
    /// As it is written.
    matcher: String,
    names: Matcher,
    condition: Option<Condition>,
    command: String,
    args: Option<Vec<String>>,
    timeout: Option<Duration>,
    background: bool,
    block_on_failure: bool,
    /// Where it is written.
    from: String,
}

/// A hook as the person sees it in a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookInfo {
    pub event: String,
    /// Empty: for all.
    pub matcher: String,
    pub command: String,
    /// The file it comes from, or `--settings`.
    pub from: String,
}

/// The hooks of the person at this computer.
#[derive(Debug, Clone, Default)]
pub struct HookSet {
    hooks: Vec<Hook>,
    /// Variables with keys of AgentOS, which no hook gets.
    hidden: Vec<String>,
    /// What does not run, and why.
    pub warnings: Vec<String>,
}

impl HookSet {
    /// Reads those in the user's configuration file. Those in a file of the
    /// project in `folder` only give a warning.
    pub fn load(folder: &Path) -> Self {
        let user = Config::user_file().filter(|path| path.is_file());
        // What is wrong with the file is said where the rest of it is read.
        let config = user.as_deref().map(Config::read_jsonc);
        let config = config.and_then(Result::ok).unwrap_or_default();
        let mut set = Self::read(&config);
        let from = user.as_ref().map(|file| file.display().to_string());
        for hook in &mut set.hooks {
            hook.from = from.clone().unwrap_or_default();
        }
        let project = Config::project_config_path(folder).filter(|path| {
            let same = |user: &PathBuf| user.canonicalize().ok() == path.canonicalize().ok();
            !user.as_ref().is_some_and(same)
        });
        if let Some(project) = project.filter(|path| has_hooks(path)) {
            set.warnings.push(format!(
                "the hooks in {} do not run: only those in your own configuration file do",
                project.display()
            ));
        }
        set
    }

    fn read(config: &Config) -> Self {
        let mut set = Self::default();
        if config.disable_all_hooks == Some(true) {
            return set;
        }
        let providers = config.providers.iter().flatten();
        let named = providers.filter_map(|(_, provider)| provider.api_key_env.clone());
        let usual = [
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ];
        set.hidden = named.chain(usual.map(str::to_owned)).collect();
        for (event, groups) in config.hooks.iter().flatten() {
            let Some(event) = EVENTS.into_iter().find(|known| known == event) else {
                let warning = format!("hooks: there is no event {event} here");
                set.warnings.push(warning);
                continue;
            };
            for group in groups {
                let matcher = group.matcher.as_deref();
                for entry in &group.hooks {
                    match Hook::read(event, matcher, entry) {
                        Ok(hook) => set.hooks.push(hook),
                        Err(why) => {
                            let command = entry.command.as_deref().unwrap_or("a hook");
                            let warning =
                                format!("hooks: {event}: `{command}` does not run: {why}");
                            set.warnings.push(warning);
                        }
                    }
                }
            }
        }
        set.sort();
        set
    }

    /// In the order in which they happen, as the list shows them.
    fn sort(&mut self) {
        self.hooks
            .sort_by_key(|hook| EVENTS.iter().position(|event| *event == hook.event));
    }

    /// Adds `groups`, which whoever started this session gave it, for it
    /// alone. They run also when those of the file are switched off.
    pub fn add(&mut self, groups: HookGroups, from: &str) {
        let given = Self::read(&Config {
            hooks: Some(groups),
            ..Config::default()
        });
        self.warnings.extend(given.warnings);
        self.hooks.extend(given.hooks.into_iter().map(|hook| Hook {
            from: from.to_owned(),
            ..hook
        }));
        for name in given.hidden {
            if !self.hidden.contains(&name) {
                self.hidden.push(name);
            }
        }
        self.sort();
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub fn list(&self) -> Vec<HookInfo> {
        let info = |hook: &Hook| HookInfo {
            event: hook.event.to_owned(),
            matcher: hook.matcher.clone(),
            command: hook.shown(),
            from: hook.from.clone(),
        };
        self.hooks.iter().map(info).collect()
    }
}

/// Whether the configuration file `path` has hooks.
fn has_hooks(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    match path.extension().is_some_and(|kind| kind == "toml") {
        true => toml::from_str::<toml::Table>(&text).is_ok_and(|all| all.contains_key("hooks")),
        false => json5::from_str::<Value>(&text).is_ok_and(|all| all.get("hooks").is_some()),
    }
}

impl Hook {
    fn read(event: &'static str, matcher: Option<&str>, entry: &HookEntry) -> Result<Self, String> {
        if entry.kind != "command" {
            return Err(format!("the type `{}` is not one AgentOS has", entry.kind));
        }
        if entry.async_rewake {
            return Err("AgentOS does not have `asyncRewake`".into());
        }
        let command = entry.command.clone().unwrap_or_default();
        if command.trim().is_empty() {
            return Err("it has no `command`".into());
        }
        let is_tool = event.contains("ToolUse") || event == "PermissionRequest";
        let condition = entry.condition.as_deref();
        if condition.is_some() && !is_tool {
            return Err("`if` is only for tool calls".into());
        }
        // These two have nothing that a matcher could look at.
        let matcher = matcher.filter(|_| !matches!(event, "UserPromptSubmit" | "Stop"));
        let timeout = entry.timeout.map(Duration::try_from_secs_f64).transpose();
        Ok(Self {
            event,
            matcher: matcher.unwrap_or_default().to_owned(),
            names: Matcher::read(matcher)?,
            condition: condition.map(Condition::read).transpose()?,
            command,
            args: entry.args.clone(),
            timeout: timeout.map_err(|_| "its `timeout` is not a time".to_owned())?,
            background: entry.background,
            block_on_failure: entry.on_failure.as_deref() == Some("block"),
            from: String::new(),
        })
    }

    fn shown(&self) -> String {
        let args = self.args.iter().flatten().cloned();
        let words: Vec<String> = std::iter::once(self.command.clone()).chain(args).collect();
        words.join(" ")
    }

    fn limit(&self) -> Duration {
        self.timeout.unwrap_or(match self.event {
            "UserPromptSubmit" => Duration::from_secs(30),
            "SessionEnd" => Duration::from_millis(1500),
            _ => Duration::from_secs(600),
        })
    }

    /// The process for a project in `folder`.
    fn process(&self, folder: &Path) -> Command {
        match &self.args {
            None => {
                let mut shell = Command::new("sh");
                shell.arg("-c").arg(&self.command);
                shell
            }
            Some(args) => {
                let folder = folder.display().to_string();
                let fill = |text: &String| text.replace(PROJECT_DIR, &folder);
                let mut program = Command::new(fill(&self.command));
                program.args(args.iter().map(fill));
                program
            }
        }
    }
}

/// How a session answers for its hooks.
pub struct Session {
    pub id: String,
    pub folder: PathBuf,
    pub model: String,
    /// The names of the MCP servers.
    pub servers: Vec<String>,
    /// `default`, `acceptEdits`, `plan` or `auto`, as it is now.
    pub mode: Box<dyn Fn() -> &'static str + Send + Sync>,
}

/// The hooks of one session.
pub struct OfSession {
    set: Arc<HookSet>,
    session: Session,
    /// The id under which a new conversation was stored since it opened.
    stored_as: OnceLock<String>,
    /// Where SessionStart leaves variables for the commands of the agent.
    env_file: Option<tempfile::NamedTempFile>,
    /// What hooks in the background said, for the next moment.
    late: Arc<Mutex<Vec<String>>>,
}

impl std::fmt::Debug for OfSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfSession")
            .field("id", &self.id())
            .field("hooks", &self.set.hooks.len())
            .finish_non_exhaustive()
    }
}

/// The name of an event, what its matcher looks at, and the fields it adds.
fn describe(
    event: &HookEvent,
    named: impl Fn(&HookedCall) -> Value,
) -> (&'static str, Vec<&str>, Value) {
    match event {
        HookEvent::SessionStart { source } => {
            ("SessionStart", vec![source], json!({ "source": source }))
        }
        HookEvent::UserPromptSubmit { prompt } => {
            ("UserPromptSubmit", vec![], json!({ "prompt": prompt }))
        }
        HookEvent::PreToolUse(call) => ("PreToolUse", vec![], named(call)),
        HookEvent::PermissionRequest(call) => ("PermissionRequest", vec![], named(call)),
        HookEvent::PostToolUse {
            call,
            result,
            duration_ms,
        } => {
            let mut fields = named(call);
            fields["tool_response"] = names::response(&call.tool, &fields["tool_input"], result);
            fields["duration_ms"] = json!(duration_ms);
            ("PostToolUse", vec![], fields)
        }
        HookEvent::PostToolUseFailure {
            call,
            error,
            duration_ms,
        } => {
            let mut fields = named(call);
            fields["error"] = json!(names::error(&call.tool, error));
            fields["is_interrupt"] = json!(false);
            fields["duration_ms"] = json!(duration_ms);
            ("PostToolUseFailure", vec![], fields)
        }
        HookEvent::Stop { again, said } => (
            "Stop",
            vec![],
            json!({ "stop_hook_active": again, "last_assistant_message": said }),
        ),
        HookEvent::Notification { kind, message } => (
            "Notification",
            vec![kind],
            json!({ "notification_type": kind, "message": message }),
        ),
        HookEvent::SessionEnd { reason } => {
            ("SessionEnd", vec![reason], json!({ "reason": reason }))
        }
    }
}

fn call_of(event: &HookEvent) -> Option<&HookedCall> {
    match event {
        HookEvent::PreToolUse(call)
        | HookEvent::PermissionRequest(call)
        | HookEvent::PostToolUse { call, .. }
        | HookEvent::PostToolUseFailure { call, .. } => Some(call),
        _ => None,
    }
}

impl OfSession {
    /// `None` when there is no hook to run.
    pub fn new(set: Arc<HookSet>, session: Session) -> Option<Arc<Self>> {
        if set.is_empty() {
            return None;
        }
        let starts = set.hooks.iter().any(|hook| hook.event == "SessionStart");
        let env_file = starts.then(tempfile::NamedTempFile::new);
        let env_file = env_file.and_then(|made| match made {
            Ok(file) => Some(file),
            Err(error) => {
                tracing::warn!("no CLAUDE_ENV_FILE for hooks: {error}");
                None
            }
        });
        Some(Arc::new(Self {
            set,
            session,
            stored_as: OnceLock::new(),
            env_file,
            late: Arc::default(),
        }))
    }

    fn id(&self) -> &str {
        self.stored_as.get().unwrap_or(&self.session.id)
    }

    /// The conversation, new until now, is stored under `id`: from here on
    /// hooks get that one, which opens it again.
    pub fn is_stored_as(&self, id: String) {
        let _ = self.stored_as.set(id);
    }

    /// Keeps `texts` for the model until the next message or call.
    pub fn add_later(&self, texts: Vec<String>) {
        self.late
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(texts);
    }

    /// The same moment for hooks: what they get on standard input.
    fn input(&self, name: &str, fields: Value) -> Value {
        let mut input = json!({
            "session_id": self.id(),
            "cwd": self.session.folder,
            "hook_event_name": name,
        });
        if !matches!(name, "SessionStart" | "SessionEnd" | "Notification") {
            input["permission_mode"] = json!((self.session.mode)());
        }
        if name == "SessionStart" {
            input["model"] = json!(self.session.model);
        }
        if let (Value::Object(input), Value::Object(fields)) = (&mut input, fields) {
            input.extend(fields);
        }
        input
    }

    fn prepare(&self, hook: &Hook) -> Command {
        let folder = &self.session.folder;
        let mut command = hook.process(folder);
        command
            .current_dir(folder)
            .env("CLAUDE_PROJECT_DIR", folder)
            .env("AGENTOS_PROJECT_DIR", folder);
        for (name, _) in std::env::vars_os() {
            let shown = name.to_string_lossy();
            let ours = shown.starts_with("AGENTOS_") && shown != "AGENTOS_PROJECT_DIR";
            if ours || self.set.hidden.iter().any(|hidden| *hidden == shown) {
                command.env_remove(&name);
            }
        }
        if let Some(file) = self
            .env_file
            .as_ref()
            .filter(|_| hook.event == "SessionStart")
        {
            command.env("CLAUDE_ENV_FILE", file.path());
        }
        command
    }

    /// Starts `hook` and goes on. What it says for the model waits in `late`.
    fn start(&self, hook: &Hook, input: Value) {
        let process = self.prepare(hook);
        let (hook, late) = (hook.clone(), self.late.clone());
        let folder = self.session.folder.clone();
        tokio::spawn(async move {
            let ran = run::run(process, input, hook.limit()).await;
            let command = hook.shown();
            let speaker = Speaker {
                event: hook.event,
                command: &command,
                block_on_failure: false,
                call: None,
                folder: &folder,
            };
            let said = speaker.hear(ran);
            let messages = said.notes.into_iter().filter_map(|note| match note.kind {
                HookNoteKind::Message => Some(note.text),
                HookNoteKind::Failed => {
                    tracing::warn!("the hook `{command}` failed: {}", note.text);
                    None
                }
                _ => None,
            });
            let texts: Vec<String> = said.context.into_iter().chain(messages).collect();
            late.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(texts);
        });
    }
}

#[async_trait::async_trait]
impl Hooks for OfSession {
    async fn run(&self, event: &HookEvent) -> HookOutcome {
        let folder = &self.session.folder;
        let named = |call: &HookedCall| {
            let of_server = names::of_server(&call.tool, &self.session.servers);
            let name = of_server.as_deref().or(names::in_claude(&call.tool));
            json!({
                "tool_name": name.unwrap_or(&call.tool),
                "tool_input": names::input_there(&call.tool, &call.input, folder),
                "tool_use_id": call.id,
            })
        };
        let (name, mut matched, fields) = describe(event, named);
        let call = call_of(event);
        if let Some(call) = call {
            matched.push(&call.tool);
            matched.extend(fields["tool_name"].as_str());
        }
        let mut seen = HashSet::new();
        let hooks: Vec<&Hook> = self
            .set
            .hooks
            .iter()
            .filter(|hook| hook.event == name && (matched.is_empty() || hook.names.takes(&matched)))
            .filter(|hook| {
                let takes = |rule: &Condition| rule.takes(&matched, &fields["tool_input"], folder);
                hook.condition.as_ref().is_none_or(takes)
            })
            .filter(|hook| seen.insert((&hook.command, &hook.args)))
            .collect();

        let mut all = HookOutcome::default();
        // Not at the end, where a text makes the model go on.
        if matches!(name, "UserPromptSubmit" | "PreToolUse" | "PostToolUse") {
            all.context =
                std::mem::take(&mut *self.late.lock().unwrap_or_else(PoisonError::into_inner));
        }
        if hooks.is_empty() {
            return all;
        }
        let input = self.input(name, fields.clone());
        let running = hooks.into_iter().filter_map(|hook| {
            if hook.background {
                self.start(hook, input.clone());
                return None;
            }
            let ran = run::run(self.prepare(hook), input.clone(), hook.limit());
            Some(async move {
                let command = hook.shown();
                let speaker = Speaker {
                    event: hook.event,
                    command: &command,
                    block_on_failure: hook.block_on_failure,
                    call: call.map(|call| (call.tool.as_str(), &call.input)),
                    folder,
                };
                speaker.hear(ran.await)
            })
        });
        for one in futures::future::join_all(running).await {
            all.block = all.block.or(one.block);
            all.ask = all.ask.or(one.ask);
            all.allow |= one.allow;
            all.input = one.input.or(all.input);
            all.result = one.result.or(all.result);
            all.context.extend(one.context);
            all.end |= one.end;
            all.notes.extend(one.notes);
        }
        all
    }

    fn env_file(&self) -> Option<PathBuf> {
        let path = self.env_file.as_ref()?.path();
        let written = std::fs::metadata(path).is_ok_and(|about| about.len() > 0);
        written.then(|| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests;
