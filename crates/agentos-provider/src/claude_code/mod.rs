//! The owner's Claude subscription as a model provider.
//!
//! Anthropic allows a subscription login only inside its own programs, so
//! this provider runs the installed, signed-in `claude` program and never
//! touches the login. The program gets no tools, settings or sessions of its
//! own: it is offered the tools of the model request through a local
//! [`McpBridge`], and every call it makes waits there while AgentOS decides,
//! runs the tool and sends the result with the next model request.
//!
//! One program serves a conversation: all model requests of a run, and after
//! its answer it is kept for the next message, which it then answers without
//! starting and reading everything again. When the conversation it has seen
//! changes (compaction), it is replaced by a new one that gets the
//! conversation as text. AgentOS's own history stays the only one that
//! counts; a kept program can go at any time. See `docs/adr/0052-claude-subscription.md`.

mod process;
mod transcript;

use std::collections::{HashMap, HashSet, hash_map::DefaultHasher};
use std::hash::{Hash as _, Hasher as _};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Value, json};

use agentos_core::ids::{RunId, ToolCallId};
use agentos_core::message::{ContentBlock, Message, Role, STEERED_PREFIX, STEERED_SUFFIX};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, RequestOrigin, StopReason};
use agentos_core::provider::{Capabilities, ModelStream, Provider, ProviderError};

use crate::anthropic::{ResponseAccumulator, handle_sse_event};
use crate::mcp_bridge::{BridgeOptions, McpBridge};
use crate::sse::SseEvent;

pub use process::{ClaudeCodeNames, ClaudeCodeStatus, PASSED_ENV, names, status};
use process::{Launch, Process, TOOL_PREFIX};

/// The program looked up on `PATH` when the configuration names none.
pub const DEFAULT_COMMAND: &str = "claude";

/// Model names the program understands. It takes full model ids too.
const MODEL_ALIASES: &[&str] = &["fable", "opus", "sonnet", "haiku"];

/// Configuration for [`ClaudeCodeProvider`].
#[derive(Debug, Clone)]
pub struct ClaudeCodeConfig {
    /// Registered-instance name used in `<name>/<model>` model specs.
    pub name: String,
    /// The program, as a name on `PATH` or a path.
    pub command: String,
    /// Longest silence of the program while it owes an answer. Zero disables
    /// the limit. Waiting for a tool result does not count.
    pub stream_idle_timeout: Duration,
    /// Operator-declared capability overrides.
    pub capabilities: Option<Capabilities>,
}

impl Default for ClaudeCodeConfig {
    fn default() -> Self {
        Self {
            name: "claude".to_owned(),
            command: DEFAULT_COMMAND.to_owned(),
            stream_idle_timeout: Duration::from_secs(600),
            capabilities: None,
        }
    }
}

/// What the provider supports when the configuration does not say otherwise.
pub fn default_capabilities() -> Capabilities {
    Capabilities {
        vision: true,
        ..Capabilities::verified_protocol_defaults()
    }
}

/// How many children are kept for a next message. Each uses about 230 MB.
const MAX_KEPT: usize = 2;
/// How long one is kept.
const KEPT_FOR: Duration = Duration::from_secs(30 * 60);
/// Head start of a message over the tool result after which it is read: they
/// reach the child on two ways.
const HEAD_START: Duration = Duration::from_millis(50);

/// The children that no stream reads from. One that is answering belongs to
/// its stream, so dropping the stream ends it.
#[derive(Default)]
struct Children {
    /// They wait for tool results, by run.
    waiting: HashMap<RunId, Live>,
    /// They have answered, the latest last, and wait for a next message.
    kept: Vec<(u64, Live)>,
    /// Numbers the kept ones.
    next: u64,
}

type Runs = Arc<Mutex<Children>>;

/// See the module documentation.
pub struct ClaudeCodeProvider {
    config: ClaudeCodeConfig,
    waiting: Runs,
}

impl ClaudeCodeProvider {
    /// Creates the provider. The program is first looked for when a request
    /// needs it.
    pub fn new(config: ClaudeCodeConfig) -> Self {
        Self {
            config,
            waiting: Runs::default(),
        }
    }

    async fn start(
        &self,
        request: &ModelRequest,
        seen: Conversation,
    ) -> Result<Live, ProviderError> {
        let bridge = if request.tools.is_empty() {
            None
        } else {
            let options = BridgeOptions {
                // Without it the program moves long results into a file,
                // which the model has no tool to read.
                tool_meta: Some(json!({ "anthropic/maxResultSizeChars": 500_000 })),
                call_id_key: Some("claudecode/toolUseId"),
            };
            let bridge = McpBridge::start(&request.tools, options)
                .await
                .map_err(|e| ProviderError::Network(format!("starting the tool bridge: {e}")))?;
            Some(bridge)
        };
        let process = Process::start(Launch {
            command: &self.config.command,
            model: &request.model,
            effort: request.effort,
            system: request.system.as_deref(),
            bridge: bridge.as_ref(),
            content: transcript::first_message(&request.messages),
        })?;
        Ok(Live {
            process,
            bridge,
            seen,
            asked: HashSet::new(),
            said: String::new(),
            unread: 1,
            is_behind: false,
        })
    }

    /// The kept child that knows the conversation of `request`, with the
    /// newest message given to it.
    async fn next_message(&self, request: &ModelRequest, now: &Conversation) -> Option<Live> {
        let mut live = {
            let mut children = lock(&self.waiting);
            let kept = &children.kept;
            let at = kept.iter().position(|(_, l)| l.follows(request, now))?;
            children.kept.remove(at).1
        };
        if live.process.has_ended() {
            return None;
        }
        let content = transcript::blocks_of(request.messages.last()?);
        live.process.say(&content).await.ok()?;
        live.unread = 1;
        live.is_behind = true;
        Some(live)
    }
}

fn lock(runs: &Runs) -> std::sync::MutexGuard<'_, Children> {
    runs.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps a child that has answered for the next message of its conversation.
fn keep(runs: &Runs, live: Live) {
    let (number, oldest) = {
        let mut children = lock(runs);
        let number = children.next;
        children.next += 1;
        children.kept.push((number, live));
        let is_full = children.kept.len() > MAX_KEPT;
        (number, is_full.then(|| children.kept.remove(0)))
    };
    drop(oldest);
    let runs = Arc::downgrade(runs);
    tokio::spawn(async move {
        tokio::time::sleep(KEPT_FOR).await;
        let Some(runs) = runs.upgrade() else { return };
        let mut children = lock(&runs);
        let at = children.kept.iter().position(|(n, _)| *n == number);
        let ended = at.map(|at| children.kept.remove(at));
        // The child ends while the list is unlocked.
        drop(children);
        drop(ended);
    });
}

/// Fingerprint of what a child was told, to notice when it changes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Conversation {
    /// Model, thinking, system prompt and tools.
    setup: u64,
    messages: Vec<u64>,
    /// The latest message that is not of tool results: where it is, and its
    /// first text.
    asked: Option<(usize, String)>,
}

fn hash(value: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.to_string().hash(&mut hasher);
    hasher.finish()
}

fn hash_message(message: &Message) -> u64 {
    hash(&json!([message.role, message.content]))
}

fn first_text(message: &Message) -> Option<&str> {
    message.content.iter().find_map(ContentBlock::as_text)
}

impl Conversation {
    fn of(request: &ModelRequest) -> Self {
        let mut messages = request.messages.iter();
        let asked = messages.rposition(transcript::is_from_person);
        let asked = asked.and_then(|at| {
            let text = first_text(&request.messages[at])?;
            Some((at, text.to_owned()))
        });
        let effort = request.effort.map(|effort| effort.as_str());
        Self {
            setup: hash(&json!([
                request.model,
                effort,
                request.system,
                request.tools
            ])),
            messages: request.messages.iter().map(hash_message).collect(),
            asked,
        }
    }

    /// Whether `messages`, whose hashes are `now`, are the same ones. In a
    /// later run the message that asked comes without what was looked up for
    /// it, which stood in front of its text and is not stored.
    fn is_start_of(&self, messages: &[Message], now: &[u64]) -> bool {
        let same = |at: usize| {
            if self.messages[at] == now[at] {
                return true;
            }
            let Some((asked, text)) = self.asked.as_ref().filter(|(asked, _)| *asked == at) else {
                return false;
            };
            let mut message = messages[*asked].clone();
            let first = message.content.iter_mut().find_map(|block| match block {
                ContentBlock::Text { text } => Some(text),
                _ => None,
            });
            let Some(first) = first.filter(|first| text.ends_with(&format!("\n\n{first}"))) else {
                return false;
            };
            first.clone_from(text);
            hash_message(&message) == self.messages[at]
        };
        self.messages.len() <= now.len() && (0..self.messages.len()).all(same)
    }
}

/// A child and what it knows.
struct Live {
    process: Process,
    bridge: Option<McpBridge>,
    /// The conversation up to its last answer, without that answer.
    seen: Conversation,
    /// Tool calls it waits for.
    asked: HashSet<ToolCallId>,
    /// The text of its last answer, when that ended a run.
    said: String,
    /// Messages it was given and has not read.
    unread: usize,
    /// The end of its last answer is not read yet, so what it prints until
    /// it reads the new message says nothing about that one.
    is_behind: bool,
}

impl Live {
    /// Whether `request` is what this child saw, plus its own answer and a
    /// new message.
    fn follows(&self, request: &ModelRequest, now: &Conversation) -> bool {
        let seen = self.seen.messages.len();
        let [answer, newest] = request.messages.get(seen..).unwrap_or_default() else {
            return false;
        };
        now.setup == self.seen.setup
            && answer.role == Role::Assistant
            && answer.text() == self.said
            && transcript::is_from_person(newest)
            && self.seen.is_start_of(&request.messages, &now.messages)
    }

    /// Whether `request` is what this child saw, plus its own answer and the
    /// results of the calls in it.
    fn continues(&self, request: &ModelRequest, now: &Conversation) -> bool {
        let seen = self.seen.messages.len();
        let [answer, results] = request.messages.get(seen..).unwrap_or_default() else {
            return false;
        };
        let called: HashSet<&str> = answer
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let answered: HashSet<&str> = results
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        now.setup == self.seen.setup
            && now.messages[..seen] == self.seen.messages[..]
            && answer.role == Role::Assistant
            && called.len() == self.asked.len()
            && self
                .asked
                .iter()
                .all(|id| called.contains(id.as_str()) && answered.contains(id.as_str()))
    }

    /// Hands the results over. A message sent meanwhile goes to the child as
    /// a message: inside a result the model would take it for the words of a
    /// tool, and rightly not follow it. Other text that AgentOS put next to
    /// the results (a note) travels with the last one.
    async fn deliver(&mut self, results: &Message) {
        let mut answers = Vec::new();
        let mut notes = Vec::new();
        let mut is_said = false;
        let mut blocks = results.content.iter().peekable();
        while let Some(block) = blocks.next() {
            match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => answers.push((tool_use_id, content.clone(), *is_error)),
                ContentBlock::Text { text } => {
                    let written = text.strip_prefix(STEERED_PREFIX);
                    let written = written.and_then(|text| text.strip_suffix(STEERED_SUFFIX));
                    if let Some(written) = written {
                        let mut content = vec![json!({ "type": "text", "text": written })];
                        // The images right after the words belong to them.
                        while let Some(image) =
                            blocks.next_if(|next| matches!(next, ContentBlock::Image { .. }))
                        {
                            content.extend(transcript::newest_block(image));
                        }
                        if self.process.say(&content).await.is_ok() {
                            self.unread += 1;
                            is_said = true;
                            continue;
                        }
                    }
                    notes.push(text.as_str());
                }
                ContentBlock::Image { .. } | ContentBlock::ToolUse { .. } => {}
            }
        }
        if is_said {
            tokio::time::sleep(HEAD_START).await;
        }
        let Some(bridge) = &self.bridge else {
            return;
        };
        if let (Some((_, content, _)), false) = (answers.last_mut(), notes.is_empty()) {
            content.push_str("\n\n");
            content.push_str(&notes.join("\n\n"));
        }
        for (id, content, is_error) in answers {
            bridge.answer(id, content, is_error);
        }
        self.asked.clear();
    }
}

#[async_trait]
impl Provider for ClaudeCodeProvider {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn capabilities(&self) -> Capabilities {
        self.config
            .capabilities
            .unwrap_or_else(default_capabilities)
    }

    fn validate_model(&self, model: &str) -> Result<(), ProviderError> {
        // A leading dash would be read as an option of the program.
        if model.trim().is_empty() || model.starts_with('-') {
            return Err(ProviderError::InvalidRequest(format!(
                "invalid model id {model:?}"
            )));
        }
        Ok(())
    }

    /// The program has no list to ask for, so this names what it accepts,
    /// once it is known to be there and signed in.
    async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        let command = self.config.command.clone();
        let status = tokio::task::spawn_blocking(move || status(&command))
            .await
            .map_err(|e| ProviderError::Network(e.to_string()))?
            .map_err(ProviderError::Auth)?;
        if status.login.is_none() {
            return Err(ProviderError::Auth(format!(
                "signed out; run `{} auth login`",
                self.config.command
            )));
        }
        Ok(MODEL_ALIASES.iter().map(|m| (*m).to_owned()).collect())
    }

    fn serves(&self, origin: &RequestOrigin) -> bool {
        origin.owner
    }

    fn run_finished(&self, run: RunId) {
        // Taken out first: the child ends while the map is unlocked.
        let live = lock(&self.waiting).waiting.remove(&run);
        drop(live);
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.complete_stream_for(request, RequestOrigin::default())
            .await
    }

    async fn complete_stream_for(
        &self,
        request: ModelRequest,
        origin: RequestOrigin,
    ) -> Result<ModelStream, ProviderError> {
        if !self.serves(&origin) {
            return Err(ProviderError::Auth(format!(
                "`{}` runs on the owner's personal Claude subscription and answers only the \
                 owner; set `fallback_models` so other people get another model",
                self.config.name
            )));
        }
        self.validate_model(&request.model)?;
        let now = Conversation::of(&request);
        let waiting = origin
            .run
            .and_then(|run| lock(&self.waiting).waiting.remove(&run))
            .filter(|live| live.continues(&request, &now));
        let known = match (waiting, request.messages.last()) {
            (Some(mut live), Some(results)) => {
                live.deliver(results).await;
                Some(live)
            }
            _ => self.next_message(&request, &now).await,
        };
        let live = match known {
            Some(mut live) => {
                live.seen = now;
                live
            }
            None => self.start(&request, now).await?,
        };
        let turn = Turn {
            live: Some(live),
            waiting: self.waiting.clone(),
            run: origin.run,
            idle: self.config.stream_idle_timeout,
            command: self.config.command.clone(),
            acc: ResponseAccumulator::default(),
            reported: None,
            limit: None,
        };
        Ok(Box::pin(futures::stream::unfold(turn, |mut turn| async {
            let item = turn.next().await?;
            Some((item, turn))
        })))
    }
}

/// An error the program reported about its model request.
struct Reported {
    kind: String,
    status: Option<u64>,
    text: String,
}

/// One answer being read.
struct Turn {
    /// `None` once the answer is complete or failed.
    live: Option<Live>,
    waiting: Runs,
    run: Option<RunId>,
    idle: Duration,
    command: String,
    acc: ResponseAccumulator,
    reported: Option<Reported>,
    /// Text about the plan's limit, once the program says it is reached.
    limit: Option<String>,
}

impl Turn {
    async fn next(&mut self) -> Option<Result<ProviderEvent, ProviderError>> {
        loop {
            let process = &mut self.live.as_mut()?.process;
            let read = if self.idle.is_zero() {
                process.next_event().await
            } else {
                match tokio::time::timeout(self.idle, process.next_event()).await {
                    Ok(read) => read,
                    Err(_) => {
                        return self.fail(ProviderError::Network(format!(
                            "the claude program sent nothing for {:?}",
                            self.idle
                        )));
                    }
                }
            };
            let event = match read {
                Ok(Some(event)) => event,
                Ok(None) => {
                    // Its last words arrive on another pipe.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let said = self.live.as_ref()?.process.stderr();
                    return self.fail(ProviderError::Network(format!(
                        "the claude program ended before its answer was complete{}{said}",
                        if said.is_empty() { "" } else { ": " }
                    )));
                }
                Err(error) => {
                    return self.fail(ProviderError::Network(format!(
                        "reading the claude program: {error}"
                    )));
                }
            };
            let live = self.live.as_mut()?;
            if event["type"] == "user" && event["isReplay"] == true {
                live.unread = live.unread.saturating_sub(1);
                live.is_behind = false;
                continue;
            }
            if live.is_behind {
                continue;
            }
            match event["type"].as_str() {
                Some("stream_event") => match self.model_event(event["event"].clone()) {
                    Ok(Some(ProviderEvent::Completed(response))) => {
                        self.complete(&response);
                        return Some(Ok(ProviderEvent::Completed(response)));
                    }
                    Ok(Some(event)) => return Some(Ok(event)),
                    Ok(None) => {}
                    Err(error) => return self.fail(error),
                },
                Some("assistant") => {
                    if let Some(kind) = event["error"].as_str() {
                        self.reported = Some(Reported {
                            kind: kind.to_owned(),
                            status: event["api_error_status"].as_u64(),
                            text: event
                                .pointer("/message/content/0/text")
                                .and_then(Value::as_str)
                                .unwrap_or(kind)
                                .to_owned(),
                        });
                    }
                }
                Some("rate_limit_event") => {
                    let info = &event["rate_limit_info"];
                    self.limit = (info["status"] == "rejected")
                        .then(|| resets_in(info["resetsAt"].as_u64(), SystemTime::now()));
                }
                // The program is done without a complete answer.
                Some("result") => {
                    let error = self.reported_error(&event);
                    return self.fail(error);
                }
                _ => {}
            }
        }
    }

    /// Maps an event of the Messages API, which the program passes on.
    fn model_event(&mut self, mut event: Value) -> Result<Option<ProviderEvent>, ProviderError> {
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        match kind.as_str() {
            // The program may have dropped an answer that broke off.
            "message_start" => self.acc = ResponseAccumulator::default(),
            "content_block_start" => {
                let name = event.pointer_mut("/content_block/name");
                if let Some(Value::String(name)) = name {
                    if let Some(own) = name.strip_prefix(TOOL_PREFIX) {
                        *name = own.to_owned();
                    }
                }
            }
            "content_block_delta" => {
                let known = [
                    "text_delta",
                    "input_json_delta",
                    "thinking_delta",
                    "signature_delta",
                ];
                let delta = event.pointer("/delta/type").and_then(Value::as_str);
                if !delta.is_some_and(|delta| known.contains(&delta)) {
                    return Ok(None);
                }
            }
            "content_block_stop" | "message_delta" | "message_stop" | "error" => {}
            // A newer program may send events this version does not know.
            _ => return Ok(None),
        }
        let event = SseEvent {
            event: kind,
            data: event.to_string(),
        };
        handle_sse_event(&mut self.acc, &event)
    }

    /// Keeps the child for the next request of the run when it now waits for
    /// tool results, and for the next message when it has answered. Lets it
    /// end otherwise.
    fn complete(&mut self, response: &ModelResponse) {
        let Some(mut live) = self.live.take() else {
            return;
        };
        let calls = response.tool_uses();
        match (self.run, &live.bridge) {
            (Some(run), Some(bridge))
                if response.stop_reason == StopReason::ToolUse && !calls.is_empty() =>
            {
                live.asked = calls.iter().map(|(id, _, _)| id.clone()).collect();
                bridge.expect(calls);
                lock(&self.waiting).waiting.insert(run, live);
            }
            // Without tools it was asked for one thing, such as a summary.
            // With an unread message it goes on by itself.
            (Some(_), Some(_))
                if response.stop_reason == StopReason::EndTurn && live.unread == 0 =>
            {
                live.said = response.text();
                keep(&self.waiting, live);
            }
            _ => drop(live),
        }
    }

    fn fail(&mut self, error: ProviderError) -> Option<Result<ProviderEvent, ProviderError>> {
        self.live = None;
        Some(Err(error))
    }

    fn reported_error(&self, result: &Value) -> ProviderError {
        let text = match (&self.reported, result["result"].as_str()) {
            (Some(reported), _) => reported.text.clone(),
            (None, Some(text)) if !text.is_empty() => text.to_owned(),
            _ => "the claude program ended without an answer".to_owned(),
        };
        let kind = self.reported.as_ref().map_or("", |r| r.kind.as_str());
        let status = self
            .reported
            .as_ref()
            .and_then(|r| r.status)
            .or_else(|| result["api_error_status"].as_u64());
        if let Some(limit) = &self.limit {
            return ProviderError::PlanLimit(limit.clone());
        }
        match (kind, status) {
            ("authentication_failed" | "oauth_org_not_allowed", _) | (_, Some(401 | 403)) => {
                ProviderError::Auth(format!(
                    "{text} (sign in with `{} auth login`, or on a server set \
                     CLAUDE_CODE_OAUTH_TOKEN to a token from `{} setup-token`)",
                    self.command, self.command
                ))
            }
            ("rate_limit" | "billing_error", _) | (_, Some(402 | 429)) => {
                ProviderError::PlanLimit(text)
            }
            ("overloaded", _) | (_, Some(529)) => ProviderError::Overloaded,
            ("invalid_request" | "model_not_found", _) | (_, Some(400..=499)) => {
                ProviderError::InvalidRequest(text)
            }
            _ => ProviderError::Network(text),
        }
    }
}

/// "it resets in 2 h 5 min", from the time in seconds since 1970.
fn resets_in(resets_at: Option<u64>, now: SystemTime) -> String {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    match resets_at.and_then(|at| at.checked_sub(now)) {
        Some(left) => {
            let minutes = left.div_ceil(60);
            match (minutes / 60, minutes % 60) {
                (0, minutes) => format!("it resets in {minutes} min"),
                (hours, minutes) => format!("it resets in {hours} h {minutes} min"),
            }
        }
        None => "the program did not say when it resets".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reset_time_is_told_in_hours_and_minutes() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |seconds: u64| resets_in(Some(1_000_000 + seconds), now);
        assert_eq!(at(90), "it resets in 2 min");
        assert_eq!(at(2 * 3600 + 5 * 60), "it resets in 2 h 5 min");
        assert_eq!(
            resets_in(None, now),
            "the program did not say when it resets"
        );
    }

    #[test]
    fn a_model_id_cannot_be_an_option() {
        let provider = ClaudeCodeProvider::new(ClaudeCodeConfig::default());
        assert!(provider.validate_model("opus").is_ok());
        assert!(provider.validate_model("--dangerously-x").is_err());
    }
}
