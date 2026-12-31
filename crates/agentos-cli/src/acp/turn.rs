//! One prompt: what the agent does, as updates, and the permission requests.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos::auto_mode::{self, AutoRun, CardAnswer, CardNote};
use agentos::wraps::Wraps;
use agentos::{AgentError, AgentEvent, OutputView, RunOptions, RunToolPolicy};
use agentos_core::hooks::HookNote;
use agentos_core::permission::{ApprovalHandler, ApprovalOutcome, PermissionRequest};
use agentos_core::provider::ProviderError;
use agentos_core::run_journal::{RunJournal, RunProgress};
use async_trait::async_trait;
use futures::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::content::Prompt;
use super::describe;
use super::mail::Letter;
use super::plan;
use super::records::{now_ms, rfc3339};
use super::rpc::{AUTH_REQUIRED, RpcError, lock};
use super::session::{Mode, Reach, Session, Turn};
use crate::approval::{EDITS, EXACT, Grant, card_answer, grant_of, note_of_hook, warnings};
use crate::chat_text::{self, keep_end, whole_lines};

/// A hook stopped the message, and has said why.
const BLOCKED: &str = "blocked";

/// Runs the prompt and returns the result of `session/prompt`.
pub async fn run(session: &Arc<Session>, turn: Turn, prompt: Prompt) -> Result<Value, RpcError> {
    let cancelled = turn.cancel.clone();
    let resting = session.hooks.clone();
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
    if let Some(hooks) = resting {
        hooks.rests();
    }
    match done {
        // The protocol's word for a message that does not count.
        Ok(BLOCKED) => Ok(json!({
            "stopReason": "refusal", "_meta": { "agentos.dev/blocked": true },
        })),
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
            "compact" | "context" => return conversation_command(session, turn, name).await,
            // A path, or a command of something else: words for the model.
            _ => {}
        }
    }
    let skill = chat_text::skill_note(&prompt.written, &session.skills);
    prompt.attached.extend(skill);
    if let Some(hooks) = &session.hooks {
        // Nobody wrote a turn for the messages of other agents.
        let written = Some(prompt.written.as_str()).filter(|text| !text.is_empty());
        let added = tokio::select! {
            added = hooks.submitted(written) => added,
            () = turn.cancel.cancelled() => return Ok("cancelled"),
        };
        match added {
            Some(added) => prompt.attached.extend(added),
            None => return Ok(BLOCKED),
        }
    }

    let agent = tokio::select! {
        agent = session.agent() => agent?,
        () = turn.cancel.cancelled() => return Ok("cancelled"),
    };
    let named = chat_text::named_files(&agent, &prompt.written, &prompt.attached).await;
    prompt.attached.extend(named);
    // What other agents wrote goes beside the words of the person.
    let letters = {
        let mut mail = lock(&session.mail);
        let letters = mail.waiting().to_vec();
        mail.given(letters.len());
        letters
    };
    let mut read: Vec<String> = letters.iter().map(Letter::for_model).collect();
    prompt.attached.extend(read.iter().cloned());
    for letter in &letters {
        session.update(&letter.update());
    }
    let title = match (prompt.written.is_empty(), letters.first()) {
        (true, Some(letter)) => format!("Message from {}", letter.from),
        _ => prompt.written.clone(),
    };
    let conversation = session.conversation(&title).await?;
    let model = lock(&session.settings).model.clone();
    let auto = crate::auto_cmd::for_run(
        &session.resolved,
        crate::auto_cmd::For::Chat(model.as_deref()),
        Some(&session.store),
        Some(conversation),
        // Not the attached files: their text is not the person's.
        &prompt.written,
        Some(turn.reach.steer.clone()),
    )
    .await
    .map_err(|error| RpcError::internal(format!("auto mode: {error:#}")))?;

    let view = Arc::new(View::new(session.clone(), turn.reach.clone()));
    let policy = RunToolPolicy {
        journal: Some(Arc::new(Watching(view.clone()))),
        output: Some(view.clone()),
        steer: Some(turn.reach.steer.clone()),
        owner: true,
        effort: session.effort(),
        ephemeral_context: match session.mode() {
            Mode::Plan => Some(plan::NOTE.to_owned()),
            _ => plan::note(session),
        },
        hooks: session.hooks.as_ref().map(|hooks| hooks.of_turn()),
        ..RunToolPolicy::default()
    };
    let options = RunOptions {
        approval: Some(Arc::new(EditorApproval {
            session: session.clone(),
            view: view.clone(),
            auto: auto.clone(),
            wraps: session.resolved.extensions.wraps(),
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
    // Nothing reads messages any more; the client still has the unread ones.
    turn.reach.steer.close();
    // Read, but the run ended before the model answered: without this the
    // client would send it again.
    view.show_joined();
    // Also after an error these are in the conversation.
    read.extend(turn.reach.steer.read_so_far());
    lock(&session.mail).read(&read);
    session.tell_mail();
    if !lock(&view.stopped).is_empty() {
        view.end_open("Did not finish.").await;
    }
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
    let undone = chat_text::undo(&session.root).await;
    session.say(&undone.map_err(RpcError::internal)?);
    Ok("end_turn")
}

async fn show_servers(session: &Session, turn: &Turn) -> Result<&'static str, RpcError> {
    let agent = tokio::select! {
        agent = session.agent() => agent?,
        () = turn.cancel.cancelled() => return Ok("cancelled"),
    };
    session.say(&chat_text::servers_text(session.servers(&agent)));
    Ok("end_turn")
}

/// `/compact` and `/context`.
async fn conversation_command(
    session: &Session,
    turn: &Turn,
    name: &str,
) -> Result<&'static str, RpcError> {
    let work = async {
        let agent = session.agent().await?;
        let conversation = lock(&session.conversation).id;
        if name == "context" {
            let counted = session.context_tokens.load(Ordering::Relaxed);
            let text = chat_text::context(&agent, conversation, counted).await;
            session.say(&text.map_err(RpcError::internal)?);
            return Ok("end_turn");
        }
        let (text, saved) = chat_text::compact(&agent, conversation)
            .await
            .map_err(RpcError::internal)?;
        session.say(&text);
        if let Some(saved) = saved {
            let before = session.context_tokens.load(Ordering::Relaxed);
            let now = before.saturating_sub(saved);
            session.context_tokens.store(now, Ordering::Relaxed);
            session.update(&json!({
                "sessionUpdate": "usage_update",
                "used": now, "size": crate::CONTEXT_TOKENS,
                "_meta": { "agentos.dev/compacted": true },
            }));
        }
        Ok("end_turn")
    };
    tokio::select! {
        done = work => done,
        () = turn.cancel.cancelled() => Ok("cancelled"),
    }
}

struct Call {
    tool: String,
    /// The diff of a file tool, kept beside its result.
    change: Option<Value>,
    open: bool,
    /// It runs, maybe longer than the turn that asked for it.
    runs: bool,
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
    counted: Mutex<agentos_core::model::Usage>,
    reach: Reach,
    /// How many messages the run has read that joined it.
    joined: Mutex<usize>,
    /// Calls that a hook stopped, until they end with its reason.
    stopped: Mutex<Vec<HookNote>>,
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("session", &self.session.id)
            .finish()
    }
}

impl View {
    fn new(session: Arc<Session>, reach: Reach) -> Self {
        Self {
            session,
            calls: tokio::sync::Mutex::default(),
            announced: Notify::new(),
            printed: Mutex::default(),
            more: Notify::new(),
            message_id: Mutex::new(uuid::Uuid::new_v4().to_string()),
            counted: Mutex::default(),
            reach,
            joined: Mutex::new(0),
            stopped: Mutex::default(),
        }
    }

    /// Shows the messages that joined the run where the model reads them.
    fn show_joined(&self) {
        let read = self.reach.steer.read_so_far();
        let mut joined = lock(&self.joined);
        for text in read.iter().skip(*joined) {
            let letters = Letter::all_in(text);
            if !letters.is_empty() {
                letters
                    .iter()
                    .for_each(|l| self.session.update(&l.update()));
                continue;
            }
            self.session.update(&json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": uuid::Uuid::new_v4().to_string(),
                "content": super::content::text_block(text),
            }));
        }
        *joined = read.len();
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
        } else if tool == plan::HAND_IN {
            // It shows the spec itself, once that is complete.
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
            runs: false,
        };
        calls.insert(id.to_owned(), call);
        drop(calls);
        self.announced.notify_waiters();
        change
    }

    /// The call is about to run. Waits until it is shown, so that its old
    /// text is read before the tool changes the file.
    async fn starts(&self, id: &str) {
        let wait = async {
            loop {
                let announced = self.announced.notified();
                tokio::pin!(announced);
                announced.as_mut().enable();
                if let Some(call) = self.calls.lock().await.get_mut(id) {
                    call.runs = true;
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
            let open = calls.iter().filter(|(_, call)| call.open && !call.runs);
            open.map(|(id, _)| id.clone()).collect()
        };
        let mut stopped = std::mem::take(&mut *lock(&self.stopped));
        for id in open {
            let of_call = |note: &HookNote| note.call_id.as_ref() == Some(&id);
            let by_hook = stopped.iter().position(of_call).map(|at| {
                let note = stopped.remove(at);
                // The reason first: the row shows only the beginning.
                format!("{}\n{}.", note.text, crate::hooked::words(&note).0)
            });
            self.end(&id, by_hook.as_deref().unwrap_or(why), true).await;
        }
        // Calls inside a script or of a subagent have no row of their own.
        stopped.iter().for_each(|note| self.session.show_hook(note));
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
                self.show_joined();
                *lock(&self.message_id) = uuid::Uuid::new_v4().to_string();
            }
            AgentEvent::ModelResponseChunk { text } => {
                let message_id = lock(&self.message_id).clone();
                session.update(&json!({
                    "sessionUpdate": "agent_message_chunk", "messageId": message_id,
                    "content": super::content::text_block(&text),
                }));
            }
            AgentEvent::ModelThinkingChunk { text } => session.update(&json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": super::content::text_block(&text),
            })),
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
            // The model may have ticked a task or changed what one stands for.
            AgentEvent::ToolExecutionCompleted { .. } | AgentEvent::ToolExecutionFailed { .. } => {
                plan::settle(session);
            }
            AgentEvent::AutomaticCall {
                call_id,
                tool,
                about,
                input,
                outcome,
            } => session.update(&describe::automatic(
                &call_id,
                &tool,
                &about,
                &input,
                outcome.as_ref(),
            )),
            AgentEvent::TurnCompleted { usage, .. } => {
                self.end_open("Not run: the rules or its input did not allow it.")
                    .await;
                let used = {
                    let mut counted = lock(&self.counted);
                    let used = usage.since(&counted);
                    *counted = usage;
                    used
                };
                session
                    .context_tokens
                    .store(used.total(), Ordering::Relaxed);
                session.update(&json!({
                    "sessionUpdate": "usage_update",
                    "used": used.total(), "size": crate::CONTEXT_TOKENS,
                    "_meta": { "agentos.dev/usage": used },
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
            AgentEvent::Hook(note) if note.call_id.is_some() => lock(&self.stopped).push(note),
            AgentEvent::Hook(note) => session.show_hook(&note),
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

impl OutputView for View {
    fn printed(&self, call: &String, bytes: &[u8]) {
        let mut printed = lock(&self.printed);
        let (kept, changed) = printed.entry(call.clone()).or_default();
        keep_end(kept, bytes);
        *changed = true;
        self.more.notify_one();
    }

    fn leave(&self) -> Option<Arc<Notify>> {
        Some(self.reach.leave.clone())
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
        self.0.starts(call).await;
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
    wraps: Wraps,
}

impl EditorApproval {
    async fn card(
        &self,
        request: &PermissionRequest,
        grant: Option<&Grant>,
        note: Option<CardNote>,
    ) -> CardAnswer {
        if let Some(hooks) = &self.session.hooks {
            hooks.asks(&request.tool);
        }
        // A call from inside a script has no id of its own.
        let own_id = request.call_id.is_none();
        let id = request
            .call_id
            .clone()
            .unwrap_or_else(|| format!("inner-{}", uuid::Uuid::new_v4()));
        let change = self.view.announce(&id, &request.tool, &request.input).await;

        let mut content = Vec::new();
        content.extend(
            warnings(request, note.as_ref())
                .iter()
                .map(|t| describe::note(t)),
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
                "optionId": "always", "kind": "allow_always",
                "name": format!("Always allow {} in this project", grant.covers),
                "_meta": { EXACT: grant.exact },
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
                if let Some(grant) = grant {
                    self.session.grants.add(&grant.keys);
                }
                Some(true)
            }
            Some("reject") => Some(false),
            _ => None,
        };
        if own_id {
            let text = if owner == Some(true) { "" } else { "Not run." };
            self.view.end(&id, text, owner != Some(true)).await;
        }
        card_answer(owner)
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
        let request = &self.wraps.open_request(request);
        let grant = grant_of(request, &self.session.root, &self.wraps);
        let covered = grant.as_ref().is_some_and(|grant| {
            (mode == Mode::AcceptEdits && grant.keys == [EDITS])
                || self.session.grants.covers(&grant.keys)
        });
        let auto = self.auto.as_ref().filter(|_| {
            mode == Mode::Auto || self.session.resolved.auto_mode == Some(auto_mode::Mode::Shadow)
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

    async fn request_from_person(&self, request: &PermissionRequest, why: &str) -> ApprovalOutcome {
        let request = &self.wraps.open_request(request);
        self.card(request, None, Some(note_of_hook(why)))
            .await
            .outcome
    }
}

#[cfg(test)]
mod tests {
    use agentos_core::tool::SideEffect;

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
    // spec: web-fetch.R-007
    // spec: auto-mode.R-022
    #[test]
    fn always_allow_names_what_it_covers_and_never_covers_a_dangerous_call() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let shell = |command: &str| {
            let input = json!({ "command": command });
            grant_of(
                &request("shell", SideEffect::ExternalProcess, input),
                &folder,
                &Wraps::default(),
            )
        };
        let grant = shell("cargo test | tail -3").unwrap();
        assert_eq!(grant.covers, "`cargo test`, `tail`");
        assert!(shell("sudo ls").is_none());
        let write = |path: &str| {
            let input = json!({ "path": path, "content": "x" });
            grant_of(
                &request("write_file", SideEffect::MutatesWorkspace, input),
                &folder,
                &Wraps::default(),
            )
        };
        assert_eq!(write("src/a.rs").unwrap().keys, [EDITS]);
        // Only this file, and never one with keys in it.
        assert_eq!(write("AGENTS.md").unwrap().keys, ["file:AGENTS.md"]);
        assert!(write(".env").is_none());
        // A command that cannot be named is allowed as it stands.
        let exact = shell("echo $(date) > now.txt").unwrap();
        assert_eq!(exact.keys, ["exactly:echo $(date) > now.txt"]);
        assert!(exact.exact && !grant.exact);
        assert!(shell("terraform plan").unwrap().exact);
        // `python3` by name would be any code.
        let script = shell("python3 gen.py | tail").unwrap();
        assert_eq!(script.keys, ["exactly:python3 gen.py | tail"]);
        assert!(!script.exact);
        assert_eq!(
            shell("cat > daily.md <<'EOF'\n`git push`\nEOF")
                .unwrap()
                .keys,
            [EDITS]
        );
        for asks in [
            "git push",
            "cd a && git push",
            "kubectl apply -f a.yaml",
            "cat .env",
            "curl -d a=b x",
        ] {
            assert!(shell(asks).is_none(), "{asks}");
        }
        let page = json!({ "url": "https://www.docs.rs/tokio" });
        let page = request("web_fetch", SideEffect::Network, page);
        let grant = grant_of(&page, &folder, &Wraps::default()).unwrap();
        assert_eq!(
            (&*grant.keys[0], &*grant.covers),
            ("web:docs.rs", "pages of docs.rs")
        );
        let mut again = request("notes.add", SideEffect::Network, json!({}));
        let mut wraps = Wraps::default();
        let grant = grant_of(&again, &folder, &wraps).unwrap();
        assert_eq!(grant.keys, ["tool:notes.add"]);
        wraps.each_time.insert("notes.add".into());
        assert!(grant_of(&again, &folder, &wraps).is_none());
        again.after_interruption = true;
        assert!(grant_of(&again, &folder, &Wraps::default()).is_none());
    }

    #[test]
    fn a_tool_behind_a_gateway_is_named_by_its_service() {
        let shown = crate::approval::shown_tool;
        let through = shown("gateos.notion__create_page");
        assert_eq!(through, "notion: create_page (gateos)");
        assert_eq!(shown("gateos.gateos__run_code"), "gateos: run_code");
        assert_eq!(shown("codeos.replace_symbol"), "codeos.replace_symbol");
        assert_eq!(shown("a.__init"), "a.__init");
        assert_eq!(shown("shell"), "shell");
    }

    #[test]
    fn output_is_shown_in_whole_lines() {
        assert_eq!(whole_lines(b"one\ntw").as_deref(), Some("one"));
        assert_eq!(whole_lines(b"on"), None);
    }
}
