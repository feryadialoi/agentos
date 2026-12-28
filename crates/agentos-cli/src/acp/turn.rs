//! One prompt: what the agent does, as updates, and the permission requests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos::auto_mode::{self, AutoRun, CardAnswer, CardNote};
use agentos::{AgentError, AgentEvent, OutputView, RunOptions, RunToolPolicy};
use agentos_core::permission::{ApprovalHandler, ApprovalOutcome, PermissionRequest};
use agentos_core::provider::ProviderError;
use agentos_core::run_journal::{RunJournal, RunProgress};
use agentos_core::tool::SideEffect;
use agentos_server::broker::{grant_covers_whole_tool, shell_grant_names};
use agentos_tools::auto_rules::{self, Verdict};
use agentos_tools::command_risk;
use async_trait::async_trait;
use futures::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::content::Prompt;
use super::describe;
use super::records::{now_ms, rfc3339};
use super::rpc::{AUTH_REQUIRED, RpcError, lock};
use super::session::{Mode, Session, Turn};

const PLAN_NOTE: &str = "Plan mode is on: only read and search. Do not change files and do not \
    run commands that change anything; such calls are refused. Answer with a plan. The person \
    leaves plan mode when they want it carried out.";

/// Runs the prompt and returns the result of `session/prompt`.
pub async fn run(session: &Arc<Session>, turn: Turn, prompt: Prompt) -> Result<Value, RpcError> {
    let cancelled = turn.cancel.clone();
    let done = tokio::select! {
        done = answer(session, &turn, prompt) => done,
        // Before the run starts nothing listens to the token; after that the
        // run ends by itself, with its results stored.
        () = async {
            cancelled.cancelled().await;
            tokio::time::sleep(Duration::from_secs(20)).await;
        } => Ok("cancelled"),
    };
    session.save();
    match done {
        Ok(reason) => Ok(json!({ "stopReason": reason })),
        Err(_) if turn.cancel.is_cancelled() => Ok(json!({ "stopReason": "cancelled" })),
        Err(error) => Err(error),
    }
}

async fn answer(
    session: &Arc<Session>,
    turn: &Turn,
    mut prompt: Prompt,
) -> Result<&'static str, RpcError> {
    if let Some(rest) = prompt.written.trim_start().strip_prefix('/') {
        let name = rest.split_whitespace().next().unwrap_or_default();
        match name {
            "undo" => return undo(session).await,
            "mcp" => return show_servers(session, turn).await,
            name if session.skills.iter().any(|(skill, _)| skill == name) => {
                prompt.attached.push(format!(
                    "The person used the command /{name}. Load the skill {name:?} with \
                     load_skill and follow it; the text after the command says what for."
                ));
            }
            // A path, or a command of something else: words for the model.
            _ => {}
        }
    }

    let agent = tokio::select! {
        agent = session.agent() => agent?,
        () = turn.cancel.cancelled() => return Ok("cancelled"),
    };
    let conversation = session.conversation(&prompt.written).await?;
    let auto = crate::auto_cmd::for_run(
        &session.resolved,
        Some(&session.store),
        Some(conversation),
        // Not the attached files: their text is not the person's.
        &prompt.written,
    )
    .await
    .map_err(|error| RpcError::internal(format!("auto mode: {error:#}")))?;

    let view = Arc::new(View::new(session.clone()));
    let policy = RunToolPolicy {
        journal: Some(Arc::new(Watching(view.clone()))),
        output: Some(view.clone()),
        owner: true,
        ephemeral_context: (session.mode() == Mode::Plan).then(|| PLAN_NOTE.to_owned()),
        ..RunToolPolicy::default()
    };
    let options = RunOptions {
        approval: Some(Arc::new(EditorApproval {
            session: session.clone(),
            view: view.clone(),
            auto: auto.clone(),
        })),
        images: std::mem::take(&mut prompt.images),
        tool_policy: policy,
        resume: None,
    };
    let message = prompt.message();
    let mut events = agent
        .stream_with_options(Some(conversation), &message, turn.cancel.clone(), options)
        .map_err(rpc_error)?;
    tokio::select! {
        () = async {
            while let Some(event) = events.next().await {
                view.event(event).await;
            }
        } => {}
        // Has no end of its own.
        () = view.show_output() => {}
    }
    let result = events.result().await;
    view.close_open("Did not finish.");
    if let Some(auto) = auto {
        auto.settle().await;
    }
    session.update(&json!({
        "sessionUpdate": "session_info_update", "updatedAt": rfc3339(now_ms()),
    }));
    match result {
        Ok(_) => Ok("end_turn"),
        Err(AgentError::Cancelled) => Ok("cancelled"),
        Err(AgentError::MaxTurns(_)) => Ok("max_turn_requests"),
        Err(AgentError::MaxOutputTokens) => Ok("max_tokens"),
        Err(error) => Err(rpc_error(error)),
    }
}

fn rpc_error(error: AgentError) -> RpcError {
    match error {
        AgentError::Provider(ProviderError::Auth(why)) => {
            RpcError::new(AUTH_REQUIRED, format!("Authentication required: {why}"))
        }
        error => RpcError::internal(error.to_string()),
    }
}

async fn undo(session: &Session) -> Result<&'static str, RpcError> {
    let undone = agentos_tools::undo::undo(&session.root)
        .await
        .map_err(|error| RpcError::internal(error.to_string()))?;
    let mut lines = Vec::new();
    lines.extend(
        undone
            .restored
            .iter()
            .map(|path| format!("- Restored `{path}`")),
    );
    lines.extend(
        undone
            .removed
            .iter()
            .map(|path| format!("- Deleted `{path}`")),
    );
    lines.extend(
        undone
            .left
            .iter()
            .map(|(path, why)| format!("- Left `{path}` as it is: {why}")),
    );
    if lines.is_empty() {
        lines.push("There is nothing to take back.".into());
    } else {
        lines.push("\nChanges made by commands or subagents are not covered.".into());
    }
    session.say(&lines.join("\n"));
    Ok("end_turn")
}

async fn show_servers(session: &Session, turn: &Turn) -> Result<&'static str, RpcError> {
    let agent = tokio::select! {
        agent = session.agent() => agent?,
        () = turn.cancel.cancelled() => return Ok("cancelled"),
    };
    let lines: Vec<String> = session
        .servers(&agent)
        .into_iter()
        .map(|(name, health)| match health {
            Ok(1) => format!("- **{name}**: connected, 1 tool"),
            Ok(tools) => format!("- **{name}**: connected, {tools} tools"),
            Err(why) => format!("- **{name}**: {}", agentos_core::secrets::redact(&why)),
        })
        .collect();
    session.say(&if lines.is_empty() {
        "No MCP servers are set up.".to_owned()
    } else {
        lines.join("\n")
    });
    Ok("end_turn")
}

struct Call {
    tool: String,
    /// The diff of a file tool, kept beside its result.
    change: Option<Value>,
    open: bool,
}

/// What the editor sees of the run.
struct View {
    session: Arc<Session>,
    calls: tokio::sync::Mutex<HashMap<String, Call>>,
    announced: Notify,
    /// Output of running commands that is not shown yet.
    printed: Mutex<HashMap<String, (Vec<u8>, bool)>>,
    more: Notify,
    message_id: Mutex<String>,
    /// Tokens of the run until the latest model answer.
    counted: Mutex<u64>,
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("session", &self.session.id)
            .finish()
    }
}

/// How much of a running command's output is shown: its end.
const MAX_LIVE: usize = 16 * 1024;

impl View {
    fn new(session: Arc<Session>) -> Self {
        Self {
            session,
            calls: tokio::sync::Mutex::default(),
            announced: Notify::new(),
            printed: Mutex::default(),
            more: Notify::new(),
            message_id: Mutex::new(uuid::Uuid::new_v4().to_string()),
            counted: Mutex::new(0),
        }
    }

    /// Shows a call that has not been shown, before it runs or is asked
    /// about. Returns its change, if it is one of a file.
    async fn announce(&self, id: &str, tool: &str, input: &Value) -> Option<Value> {
        let mut calls = self.calls.lock().await;
        if let Some(call) = calls.get(id) {
            return call.change.clone();
        }
        let session = &self.session;
        let (mut change, mut open) = (None, true);
        if let Some(entries) = describe::plan(tool, input) {
            session.update(&describe::plan_update(
                &entries,
                session.abilities.plan_updates,
            ));
            open = false;
        } else {
            let mut update = describe::call(id, tool, input, &session.cwd);
            update["sessionUpdate"] = json!("tool_call");
            update["status"] = json!("pending");
            let (root, cwd) = (&session.root, &session.cwd);
            let files = session.host.files.as_ref();
            if let Some(found) = describe::change(tool, input, root, cwd, files).await {
                update["content"] = json!([found.diff]);
                if let Some(line) = found.line {
                    update["locations"][0]["line"] = json!(line);
                }
                change = Some(found.diff);
            }
            session.update(&update);
        }
        let call = Call {
            tool: tool.to_owned(),
            change: change.clone(),
            open,
        };
        calls.insert(id.to_owned(), call);
        drop(calls);
        self.announced.notify_waiters();
        change
    }

    /// Waits until the call is shown, so that its old text is read before
    /// the tool changes the file.
    async fn is_announced(&self, id: &str) {
        let wait = async {
            loop {
                let announced = self.announced.notified();
                tokio::pin!(announced);
                announced.as_mut().enable();
                if self.calls.lock().await.contains_key(id) {
                    return;
                }
                announced.await;
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), wait).await;
    }

    async fn end(&self, id: &str, text: &str, is_error: bool) {
        // First, so that no output comes after the result.
        lock(&self.printed).remove(id);
        let mut calls = self.calls.lock().await;
        let Some(call) = calls.get_mut(id).filter(|call| call.open) else {
            return;
        };
        call.open = false;
        let update = describe::ended(id, &call.tool, text, is_error, call.change.clone());
        self.session.update(&update);
    }

    /// Ends the calls that ended without a word.
    async fn end_open(&self, why: &str) {
        let open: Vec<String> = {
            let calls = self.calls.lock().await;
            let open = calls.iter().filter(|(_, call)| call.open);
            open.map(|(id, _)| id.clone()).collect()
        };
        for id in open {
            self.end(&id, why, true).await;
        }
    }

    fn close_open(self: &Arc<Self>, why: &'static str) {
        // Nothing else holds the calls any more: the run has ended.
        if let Ok(mut calls) = self.calls.try_lock() {
            for (id, call) in calls.iter_mut().filter(|(_, call)| call.open) {
                call.open = false;
                let update = describe::ended(id, &call.tool, why, true, call.change.clone());
                self.session.update(&update);
            }
        }
    }

    async fn event(&self, event: AgentEvent) {
        let session = &self.session;
        match event {
            AgentEvent::TurnStarted { .. } => {
                *lock(&self.message_id) = uuid::Uuid::new_v4().to_string();
            }
            AgentEvent::ModelResponseChunk { text } => {
                let message_id = lock(&self.message_id).clone();
                session.update(&json!({
                    "sessionUpdate": "agent_message_chunk", "messageId": message_id,
                    "content": super::content::text_block(&text),
                }));
            }
            AgentEvent::ToolCallRequested { call } => {
                self.announce(&call.id, &call.tool, &call.input).await;
            }
            AgentEvent::ToolCallResolved {
                call_id,
                approved: false,
            } => self.end(&call_id, "Not run.", true).await,
            AgentEvent::ToolExecutionStarted { call_id, .. } => {
                let calls = self.calls.lock().await;
                if calls.get(&call_id).is_some_and(|call| call.open) {
                    session.update(&json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id, "status": "in_progress",
                    }));
                }
            }
            // The journal has the results; the finish check has no other.
            AgentEvent::ToolExecutionCompleted { call_id, .. } if is_finish_check(&call_id) => {
                self.end(&call_id, "The check passed.", false).await;
            }
            AgentEvent::ToolExecutionFailed { call_id, error } if is_finish_check(&call_id) => {
                self.end(&call_id, &error, true).await;
            }
            AgentEvent::TurnCompleted { usage, .. } => {
                self.end_open("Not run: the rules or its input did not allow it.")
                    .await;
                let used = {
                    let mut counted = lock(&self.counted);
                    let used = usage.total().saturating_sub(*counted);
                    *counted = usage.total();
                    used
                };
                session.update(&json!({
                    "sessionUpdate": "usage_update",
                    "used": used, "size": crate::CONTEXT_TOKENS,
                }));
            }
            AgentEvent::ContextCompacted { dropped, .. } if session.abilities.compaction => {
                tracing::debug!(dropped, "conversation compacted");
                session.update(&json!({
                    "sessionUpdate": "compaction_update",
                    "compactionId": uuid::Uuid::new_v4().to_string(),
                    "status": "completed",
                }));
            }
            AgentEvent::ModelFallback {
                from,
                to,
                error_class,
            } => {
                let title = format!("Answering with {to}");
                let why = format!("{from} failed ({error_class}).");
                session.tell("warning", &title, &why, false);
            }
            _ => {}
        }
    }

    /// Shows what commands print, a few times a second at most.
    async fn show_output(&self) {
        loop {
            self.more.notified().await;
            {
                let mut printed = lock(&self.printed);
                for (id, (bytes, changed)) in printed.iter_mut().filter(|(_, (_, new))| *new) {
                    *changed = false;
                    let Some(text) = whole_lines(bytes) else {
                        continue;
                    };
                    self.session.update(&json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "content": [describe::note(&describe::fenced(&text, ""))],
                    }));
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

fn is_finish_check(id: &str) -> bool {
    id.starts_with("finish-check-")
}

/// Up to the last line break: a secret that is only half there could not be
/// recognised.
fn whole_lines(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().rposition(|byte| *byte == b'\n')?;
    let text = String::from_utf8_lossy(&bytes[..end]);
    Some(agentos_core::secrets::redact_owned(text.into_owned())).filter(|text| !text.is_empty())
}

impl OutputView for View {
    fn printed(&self, call: &String, bytes: &[u8]) {
        let mut printed = lock(&self.printed);
        let (kept, changed) = printed.entry(call.clone()).or_default();
        kept.extend_from_slice(bytes);
        if kept.len() > MAX_LIVE {
            // From the start of a line, for the same reason as above.
            let from = kept.len() - MAX_LIVE;
            let line = kept[from..].iter().position(|byte| *byte == b'\n');
            kept.drain(..from + line.map_or(0, |at| at + 1));
        }
        *changed = true;
        self.more.notify_one();
    }
}

/// Gets the results of the calls, which the events do not carry.
#[derive(Debug)]
struct Watching(Arc<View>);

#[async_trait]
impl RunJournal for Watching {
    async fn began(&self, _position: usize) -> Result<(), String> {
        Ok(())
    }

    async fn answered(&self, _progress: &RunProgress) -> Result<(), String> {
        Ok(())
    }

    async fn started(&self, call: &String, _tool: &str) -> Result<(), String> {
        self.0.is_announced(call).await;
        Ok(())
    }

    async fn finished(&self, call: &String, content: &str, is_error: bool) -> Result<(), String> {
        self.0.end(call, content, is_error).await;
        Ok(())
    }
}

/// Answers permission requests in the editor.
struct EditorApproval {
    session: Arc<Session>,
    view: Arc<View>,
    auto: Option<Arc<AutoRun>>,
}

/// What an "Always allow" on a call covers.
struct Grant {
    keys: Vec<String>,
    name: String,
}

const EDITS: &str = "edits";

/// `None` when only a person can allow the call, each time.
fn grant_of(request: &PermissionRequest, folder: &std::path::Path) -> Option<Grant> {
    if request.after_interruption
        || command_risk::needs_fresh_approval(&request.tool, &request.input)
    {
        return None;
    }
    if request.tool == "shell" {
        let names = shell_grant_names(&request.tool, &request.input);
        let shown: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
        return (!names.is_empty()).then(|| Grant {
            keys: names.iter().map(|name| format!("shell:{name}")).collect(),
            name: format!("Always allow {} in this session", shown.join(", ")),
        });
    }
    if request.side_effect == SideEffect::MutatesWorkspace
        && !grant_covers_whole_tool(&request.tool)
    {
        let ordinary = matches!(
            auto_rules::judge(&request.tool, &request.input, folder),
            Verdict::Safe(_)
        );
        return ordinary.then(|| Grant {
            keys: vec![EDITS.into()],
            name: "Always allow file edits in this session".into(),
        });
    }
    Some(Grant {
        keys: vec![format!("tool:{}", request.tool)],
        name: format!("Always allow {} in this session", request.tool),
    })
}

impl EditorApproval {
    async fn card(
        &self,
        request: &PermissionRequest,
        grant: Option<&Grant>,
        note: Option<CardNote>,
    ) -> CardAnswer {
        // A call from inside a script has no id of its own.
        let own_id = request.call_id.is_none();
        let id = request
            .call_id
            .clone()
            .unwrap_or_else(|| format!("inner-{}", uuid::Uuid::new_v4()));
        let change = self.view.announce(&id, &request.tool, &request.input).await;

        let mut content = Vec::new();
        let risks = command_risk::assess_tool_call(&request.tool, &request.input)
            .filter(command_risk::Risk::is_risky)
            .map(|risk| format!("Careful: {}.", risk.matches.join(", ")));
        let again = request
            .after_interruption
            .then(|| "This call may have run already, before it was interrupted.".to_owned());
        let why = note
            .as_ref()
            .map(|note| format!("Why it asks: {}", note.reason));
        content.extend(
            [risks, again, why]
                .into_iter()
                .flatten()
                .map(|t| describe::note(&t)),
        );
        content.extend(describe::details(&request.tool, &request.input));
        content.extend(change);

        let mut call = describe::call(&id, &request.tool, &request.input, &self.session.cwd);
        call["status"] = json!("pending");
        if !content.is_empty() {
            call["content"] = json!(content);
        }
        let mut options = vec![json!({
            "optionId": "allow", "name": "Allow", "kind": "allow_once",
        })];
        let grant = grant.filter(|_| !note.is_some_and(|note| note.once_only));
        if let Some(grant) = grant {
            options.push(json!({
                "optionId": "always", "name": grant.name, "kind": "allow_always",
            }));
        }
        options.push(json!({ "optionId": "reject", "name": "Reject", "kind": "reject_once" }));

        let answer = self
            .session
            .client
            .request(
                "session/request_permission",
                &json!({
                    "sessionId": self.session.id, "toolCall": call, "options": options,
                }),
            )
            .await;
        let chosen = answer.ok().and_then(|answer| {
            let outcome = &answer["outcome"];
            (outcome["outcome"] == "selected")
                .then(|| outcome["optionId"].as_str().map(str::to_owned))
        });
        // Only an answer that was offered allows anything.
        let owner = match chosen.flatten().as_deref() {
            Some("allow") => Some(true),
            Some("always") if grant.is_some() => {
                let keys = grant.into_iter().flat_map(|grant| grant.keys.clone());
                lock(&self.session.grants).extend(keys);
                Some(true)
            }
            Some("reject") => Some(false),
            _ => None,
        };
        if own_id {
            let text = if owner == Some(true) { "" } else { "Not run." };
            self.view.end(&id, text, owner != Some(true)).await;
        }
        CardAnswer {
            outcome: match owner {
                Some(true) => ApprovalOutcome::Approved,
                Some(false) => ApprovalOutcome::Denied,
                None => ApprovalOutcome::NoAnswer,
            },
            owner,
        }
    }
}

#[async_trait]
impl ApprovalHandler for EditorApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        self.request_approval_outcome(request).await == ApprovalOutcome::Approved
    }

    async fn request_approval_outcome(&self, request: &PermissionRequest) -> ApprovalOutcome {
        let mode = self.session.mode();
        if mode == Mode::Plan
            && !super::host::only_looks(&request.tool, request.side_effect, &request.input)
        {
            return ApprovalOutcome::Denied;
        }
        let grant = grant_of(request, &self.session.root);
        let covered = grant.as_ref().is_some_and(|grant| {
            let given = lock(&self.session.grants);
            grant
                .keys
                .iter()
                .all(|key| given.contains(key) || (mode == Mode::AcceptEdits && key == EDITS))
        });
        let auto = self.auto.as_ref().filter(|_| {
            mode == Mode::Auto || self.session.resolved.auto_mode == auto_mode::Mode::Shadow
        });
        match auto {
            Some(auto) => {
                auto.resolve(request, covered, |note| {
                    self.card(request, grant.as_ref(), note)
                })
                .await
            }
            None if covered => ApprovalOutcome::Approved,
            None => self.card(request, grant.as_ref(), None).await.outcome,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tool: &str, side_effect: SideEffect, input: Value) -> PermissionRequest {
        PermissionRequest {
            tool: tool.into(),
            input,
            side_effect,
            workspace: None,
            after_interruption: false,
            call_id: None,
        }
    }

    // spec: acp-server.R-017
    #[test]
    fn always_allow_names_what_it_covers_and_never_covers_a_dangerous_call() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let shell = |command: &str| {
            let input = json!({ "command": command });
            grant_of(
                &request("shell", SideEffect::ExternalProcess, input),
                &folder,
            )
        };
        let grant = shell("cargo test | tail -3").unwrap();
        assert_eq!(
            grant.name,
            "Always allow `cargo test`, `tail` in this session"
        );
        assert!(shell("sudo ls").is_none());
        let write = |path: &str| {
            let input = json!({ "path": path, "content": "x" });
            grant_of(
                &request("write_file", SideEffect::MutatesWorkspace, input),
                &folder,
            )
        };
        assert_eq!(write("src/a.rs").unwrap().keys, [EDITS]);
        assert!(write("AGENTS.md").is_none());
        let mut again = request("notes.add", SideEffect::Network, json!({}));
        assert_eq!(grant_of(&again, &folder).unwrap().keys, ["tool:notes.add"]);
        again.after_interruption = true;
        assert!(grant_of(&again, &folder).is_none());
    }

    #[test]
    fn output_is_shown_in_whole_lines() {
        assert_eq!(whole_lines(b"one\ntw").as_deref(), Some("one"));
        assert_eq!(whole_lines(b"on"), None);
    }
}
