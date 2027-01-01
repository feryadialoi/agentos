//! The agent execution loop.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::{Instrument, warn};

use agentos_core::events::{AgentEvent, ToolCallView};
use agentos_core::hooks::{
    self, HookEvent, HookNote, HookNoteKind, HookOutcome, HookedCall, Hooks, RunHooks,
};
use agentos_core::ids::{MessageId, RunId, SessionId, ToolCallId};
use agentos_core::message::{ContentBlock, Message, Role, STEERED_SUFFIX};
use agentos_core::model::{
    ModelRequest, ModelResponse, ProviderEvent, RequestOrigin, StopReason, Usage,
};
use agentos_core::permission::{
    ApprovalHandler, ApprovalOutcome, Decision, PermissionPolicy, PermissionRequest,
};
use agentos_core::provider::{Provider, ProviderError};
use agentos_core::run_journal::{Resumption, RunJournal, RunProgress, SavedResult};
use agentos_core::state::AgentState;
use agentos_core::tool::{SideEffect, ToolContext, ToolError, ToolOutput, without_about};

use agentos_session::SessionStore;

use agentos_tools::ToolRegistry;

use crate::aside::{self, Aside};
use crate::compaction::{
    ContextCompactor, keep_last_within_budget, pairing_is_intact, reclaimable_tokens,
    retain_loaded_skills, successful_skill_loads,
};
use crate::error::AgentError;
use crate::{extension, finish_check, project_rules};

/// Per-run tool exposure and execution policy. This mirrors the Agent SDK's
/// `allowed_tools` boundary: tools outside the allowlist are neither shown to
/// the model nor executable if a provider nevertheless requests one.
#[derive(Debug, Clone, Default)]
pub struct RunToolPolicy {
    pub allowed_tools: Option<HashSet<String>>,
    pub workspace: Option<std::path::PathBuf>,
    /// Who this run acts for; handed to every tool as `ToolContext::caller`.
    pub caller: Option<agentos_core::tool::ToolCaller>,
    /// Messages the person sent while this run works. They join the
    /// conversation after the next batch of tool results, so the model
    /// sees them at its next request without the run restarting.
    pub steer: Option<std::sync::Arc<SteerQueue>>,
    /// Context for this run only (recalled memory, persona): every model
    /// request of the run carries it as a leading block of this run's user
    /// message, but it is never written to the session store and never
    /// part of the history compaction sees.
    pub ephemeral_context: Option<String>,
    /// Tokens (input plus output) this run may use. Checked before every
    /// model request: once the run's usage is at or over the budget, the
    /// request is not sent and the run ends with
    /// [`AgentError::TokenBudget`]. The cost of a response is only known
    /// when it arrives, so the response that crosses the budget is kept:
    /// a final answer still completes the run, and a tool-call response
    /// still gets its tool results stored before the run stops.
    pub token_budget: Option<u64>,
    /// Tools that need a permission card in this run even when the
    /// permission policy allows them (a policy `Deny` still denies). Used
    /// for tools classed `ReadOnly` that a non-operator should not run
    /// unprompted.
    pub card_tools: HashSet<String>,
    /// Whether the run is made for the owner of this deployment. Model
    /// requests carry it ([`RequestOrigin::owner`]) and tools see it
    /// ([`ToolContext::owner`]). Off unless whoever starts the run knows.
    pub owner: bool,
    /// Nobody sent this run just now: a reminder or another schedule started
    /// it. Auto mode leaves such a run alone.
    pub unattended: bool,
    /// Saves this run's progress and its tool calls as they start and end
    /// (ADR 0055). `None` saves nothing.
    pub journal: Option<Arc<dyn RunJournal>>,
    /// Asks the run to stop at its next step, to go on later from what it
    /// saved. It then ends with [`AgentError::Paused`]. Only for a run whose
    /// owner resumes it.
    pub pause: Option<CancellationToken>,
    /// Shows what a shell command prints while it runs.
    pub output: Option<Arc<dyn OutputView>>,
    /// How hard the model thinks in this run.
    pub effort: Option<agentos_core::model::Effort>,
    /// The hooks of the session, for tool calls and the end of the turn.
    pub hooks: Option<Arc<dyn Hooks>>,
}

/// Shows the output of tool calls while they run. Not masked for secrets and
/// not kept: the result of the call comes separately.
pub trait OutputView: Send + Sync + std::fmt::Debug {
    /// `call` printed this. May be cut inside a character. Must not block.
    fn printed(&self, call: &ToolCallId, bytes: &[u8]);

    /// Notifying it moves the shell commands that run now to the
    /// background, so that the turn goes on without them.
    fn leave(&self) -> Option<Arc<tokio::sync::Notify>> {
        None
    }
}

/// A message for a running turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Steered {
    /// What the person wrote.
    pub text: String,
    /// What the model reads instead, when something goes with the words.
    pub for_model: Option<String>,
    /// The images of the message.
    pub images: Vec<ContentBlock>,
}

impl From<String> for Steered {
    fn from(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

impl From<&str> for Steered {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl Steered {
    /// The message as the model gets it: the marked words, then its images.
    fn into_blocks(self) -> impl Iterator<Item = ContentBlock> {
        let text = self.for_model.unwrap_or(self.text);
        let text = format!("{STEERED_PREFIX}{text}{STEERED_SUFFIX}");
        std::iter::once(ContentBlock::Text { text }).chain(self.images)
    }
}

/// Messages waiting to join a running turn ("steer"). Once the run has
/// ended the queue is closed: `push` refuses, and whatever arrived after
/// the last model request is handed back by `close` for the caller to
/// run as a normal follow-up.
#[derive(Debug, Default)]
pub struct SteerQueue {
    inner: std::sync::Mutex<(bool, Vec<Steered>)>,
    /// Messages the run has read.
    read: std::sync::Mutex<Vec<String>>,
    /// Wakes a run waiting on a permission card or a command when a message
    /// arrives.
    arrived: tokio::sync::Notify,
}

pub use agentos_core::message::STEERED_PREFIX;

impl SteerQueue {
    /// The queue of a run that goes on after a restart: `read` are the
    /// messages it had read, `waiting` the ones it had not.
    pub fn going_on(read: Vec<String>, waiting: Vec<String>) -> Self {
        let waiting = waiting.into_iter().map(Steered::from).collect();
        Self {
            inner: std::sync::Mutex::new((false, waiting)),
            read: std::sync::Mutex::new(read),
            arrived: tokio::sync::Notify::new(),
        }
    }

    /// Adds a message; `false` when the run already ended.
    pub fn push(&self, message: impl Into<Steered>) -> bool {
        {
            let mut inner = self.inner.lock().expect("steer queue");
            if inner.0 {
                return false;
            }
            inner.1.push(message.into());
        }
        self.arrived.notify_waiters();
        true
    }

    /// Resolves once a message is waiting (at once if one already is).
    pub async fn message_waiting(&self) {
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            // Registered before the check, so a push between the check and
            // the await still wakes this waiter.
            arrived.as_mut().enable();
            if self.is_waiting() {
                return;
            }
            arrived.await;
        }
    }

    /// Whether a message is there that the run has not read.
    pub fn is_waiting(&self) -> bool {
        let inner = self.inner.lock().expect("steer queue");
        !inner.0 && !inner.1.is_empty()
    }

    /// Takes the waiting messages (none once closed).
    pub fn drain(&self) -> Vec<Steered> {
        let mut inner = self.inner.lock().expect("steer queue");
        if inner.0 {
            return Vec::new();
        }
        let waiting = std::mem::take(&mut inner.1);
        let mut read = self.read.lock().expect("steer queue");
        read.extend(waiting.iter().map(|message| message.text.clone()));
        waiting
    }

    /// What the person wrote in every message the run has read so far,
    /// oldest first.
    pub fn read_so_far(&self) -> Vec<String> {
        self.read.lock().expect("steer queue").clone()
    }

    /// Closes the queue and returns messages no model request has seen.
    pub fn close(&self) -> Vec<Steered> {
        let mut inner = self.inner.lock().expect("steer queue");
        inner.0 = true;
        std::mem::take(&mut inner.1)
    }
}

impl RunToolPolicy {
    pub fn allow_only(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            allowed_tools: Some(names.into_iter().map(Into::into).collect()),
            ..Self::default()
        }
    }

    /// Marks the run as made for the owner, or not (see
    /// [`RunToolPolicy::owner`]).
    pub fn with_owner(mut self, owner: bool) -> Self {
        self.owner = owner;
        self
    }

    /// Marks the run as started without a person (see
    /// [`RunToolPolicy::unattended`]).
    pub fn with_unattended(mut self, unattended: bool) -> Self {
        self.unattended = unattended;
        self
    }

    /// Makes these tools ask for a permission card in this run (see
    /// [`RunToolPolicy::card_tools`]).
    pub fn with_card_tools(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.card_tools.extend(names.into_iter().map(Into::into));
        self
    }

    /// Sets the run's token budget (see [`RunToolPolicy::token_budget`]).
    pub fn with_token_budget(mut self, tokens: u64) -> Self {
        self.token_budget = Some(tokens);
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<std::path::PathBuf>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    pub fn with_caller(mut self, caller: agentos_core::tool::ToolCaller) -> Self {
        self.caller = Some(caller);
        self
    }

    pub fn with_steer(mut self, steer: std::sync::Arc<SteerQueue>) -> Self {
        self.steer = Some(steer);
        self
    }

    /// Saves the run's tool calls (see [`RunToolPolicy::journal`]).
    pub fn with_journal(mut self, journal: Arc<dyn RunJournal>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Lets `pause` stop the run between steps (see [`RunToolPolicy::pause`]).
    pub fn with_pause(mut self, pause: CancellationToken) -> Self {
        self.pause = Some(pause);
        self
    }

    fn is_pausing(&self) -> bool {
        self.pause.as_ref().is_some_and(|p| p.is_cancelled())
    }

    /// Sets the per-run context (see [`RunToolPolicy::ephemeral_context`]);
    /// empty text sets none.
    pub fn with_ephemeral_context(mut self, context: impl Into<String>) -> Self {
        let context = context.into();
        self.ephemeral_context = (!context.trim().is_empty()).then_some(context);
        self
    }

    fn allows(&self, name: &str) -> bool {
        // Reaches only what `shell` started, so it is a part of that tool.
        let name = match name {
            "background_command" => "shell",
            name => name,
        };
        self.allowed_tools
            .as_ref()
            .is_none_or(|allowed| allowed.contains(name))
    }
}

/// Tunables of the execution loop.
#[derive(Debug, Clone)]
pub struct ExecutionConfig {
    /// Maximum model turns (a turn = one model request). No limit by
    /// default: long work is normal, and a run that repeats the same call
    /// stops by itself.
    pub max_turns: u32,
    /// Maximum tool calls executed concurrently within one turn.
    pub tool_concurrency: usize,
    /// `max_tokens` sent to the provider.
    pub max_output_tokens: u32,
    /// Sampling temperature, if set.
    pub temperature: Option<f32>,
    /// Approximate upper bound on conversation tokens ahead of a new model
    /// request; the run fails fast instead of silently overflowing the
    /// provider's context window (ADR 0008). `None` disables the guard.
    pub max_context_tokens: Option<u64>,
    /// Soft threshold that triggers compaction (before the hard guard).
    /// Compaction runs when this is set, a compactor is installed, and the
    /// estimate exceeds the threshold.
    pub compaction_threshold: Option<u64>,
    /// How many trailing messages compaction always keeps.
    pub compact_keep_last: usize,
    /// Bounded re-requests of the *same* turn when a mid-stream provider
    /// failure kills the stream before `Completed` (SSE truncation,
    /// transport drops, early stream end). Safe by construction: no
    /// assistant message exists yet for the failed turn, deltas were
    /// display-only. `0` disables. Establishment failures are retried by
    /// [`agentos_provider::retry::RetryingProvider`] instead.
    pub midstream_retry_attempts: u32,
    /// Stuck-loop guard: after this many consecutive calls of one tool with
    /// byte-identical arguments and an identical result, the model gets a
    /// note that the call is not making progress; one more identical call
    /// stops the run. `0` disables.
    pub stuck_call_threshold: u32,
    /// Gives the model the rules in the workspace's `AGENTS.md` files. For
    /// agents that work on a project; off for one that only chats, because
    /// whoever can write into its workspace could then instruct it.
    pub project_rules: bool,
    /// Shell command that must pass before a run that changed files may
    /// finish. It runs without an approval, so it may only come from the
    /// owner's configuration, never from the workspace's rules.
    pub finish_check: Option<String>,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            max_turns: u32::MAX,
            tool_concurrency: 8,
            max_output_tokens: 8192,
            temperature: None,
            max_context_tokens: None,
            compaction_threshold: None,
            compact_keep_last: 8,
            midstream_retry_attempts: 4,
            stuck_call_threshold: 4,
            project_rules: false,
            finish_check: None,
        }
    }
}

/// Tells whoever watches that a requested call ends without running.
/// Without it the call would look as if it were still checked.
fn refused(call_id: &ToolCallId, why: &str) -> AgentEvent {
    AgentEvent::ToolExecutionFailed {
        call_id: call_id.clone(),
        error: agentos_core::secrets::redact(why).into_owned(),
    }
}

/// Consecutive identical tool calls (same tool, byte-identical arguments,
/// identical result) seen in one run.
#[derive(Default)]
struct RepeatTracker {
    last: Option<(String, String, String, bool)>,
    count: u32,
    nudged: bool,
}

/// What the stuck-loop guard decided for one call.
enum Repeat {
    Fine,
    Nudge(u32),
    Stop(u32),
}

impl RepeatTracker {
    fn observe(
        &mut self,
        threshold: u32,
        name: &str,
        input: &serde_json::Value,
        result: &ContentBlock,
    ) -> Repeat {
        let ContentBlock::ToolResult {
            content, is_error, ..
        } = result
        else {
            return Repeat::Fine;
        };
        let key = (
            name.to_owned(),
            without_about(name, input).to_string(),
            content.clone(),
            *is_error,
        );
        if self.last.as_ref() == Some(&key) {
            self.count += 1;
        } else {
            *self = Self {
                last: Some(key),
                count: 1,
                nudged: false,
            };
        }
        if threshold == 0 || self.count < threshold {
            Repeat::Fine
        } else if !self.nudged {
            self.nudged = true;
            Repeat::Nudge(self.count)
        } else {
            Repeat::Stop(self.count)
        }
    }
}

/// Whether a mid-stream provider error is a transport-class condition
/// the same turn may survive by re-requesting: network failures and
/// gateway stream truncations (`bad SSE data`, `malformed SSE data`
/// — parse deaths of otherwise valid protocol resumes). Request-shape
/// and authentication failures are not: they fail fast.
fn midstream_retryable(err: &ProviderError) -> bool {
    match err {
        ProviderError::RateLimited { .. }
        | ProviderError::Overloaded
        | ProviderError::Network(_) => true,
        ProviderError::Protocol(message) => {
            message.starts_with("bad SSE data") || message.starts_with("malformed SSE data")
        }
        ProviderError::Auth(_) | ProviderError::InvalidRequest(_) | ProviderError::PlanLimit(_) => {
            false
        }
    }
}

/// Tells the provider that the run is over when it goes out of scope.
struct RunFinished<'a> {
    provider: &'a dyn Provider,
    run_id: RunId,
}

impl Drop for RunFinished<'_> {
    fn drop(&mut self) {
        self.provider.run_finished(self.run_id);
    }
}

/// Exponential backoff for mid-stream retries: 500 ms, 1 s, 2 s, …
/// capped at 8 s (mirrors `RetryPolicy` defaults without depending on
/// the provider crate).
fn midstream_backoff(attempt: u32) -> Duration {
    Duration::from_millis(500)
        .checked_mul(1 << (attempt.saturating_sub(1)).min(4))
        .unwrap_or(Duration::from_secs(8))
        .min(Duration::from_secs(8))
}

/// Waits out one retry backoff; cancellation ends the wait and the run at once.
async fn midstream_wait(cancel: &CancellationToken, attempt: u32) -> Result<(), AgentError> {
    tokio::select! {
        _ = cancel.cancelled() => Err(AgentError::Cancelled),
        _ = tokio::time::sleep(midstream_backoff(attempt)) => Ok(()),
    }
}

fn warn_midstream_retry(provider: &dyn Provider, attempt: u32, error: impl std::fmt::Display) {
    warn!(
        provider = provider.name(),
        attempt,
        error = %error,
        "retrying model stream after mid-stream failure"
    );
}

/// Outcome of a successful run.
#[derive(Debug, Clone)]
pub struct RunResult {
    pub run_id: RunId,
    /// Durable session owning this conversation, when persistence is on.
    pub session_id: Option<SessionId>,
    /// Final assistant text.
    pub text: String,
    pub usage: Usage,
    pub turns: u32,
    pub tool_calls: u32,
    pub final_state: AgentState,
}

impl RunResult {
    /// Final assistant text.
    pub fn text(&self) -> &str {
        &self.text
    }
}

pub(crate) type EventSink = Option<mpsc::Sender<AgentEvent>>;

/// Validates a state transition, records it, and reports internal errors.
async fn transition(
    state: &mut AgentState,
    events: &EventSink,
    run_id: RunId,
    to: AgentState,
) -> Result<(), AgentError> {
    match state.transition(to) {
        Ok(next) => {
            *state = next;
            emit(
                events,
                AgentEvent::RunStateEntered {
                    run_id,
                    state: next,
                },
            )
            .await;
            Ok(())
        }
        Err(e) => Err(AgentError::Internal(format!(
            "state transition failed: {e}"
        ))),
    }
}

/// Session persistence for a run (best-effort; see ADR 0007).
struct SessionHandle {
    store: Arc<dyn SessionStore>,
    id: SessionId,
    /// How many messages it held when the run was handed to it.
    stored: usize,
}

impl SessionHandle {
    /// Appends a message; storage failures are logged, never fatal, so the
    /// model-visible conversation cannot be corrupted by backend issues.
    async fn persist(&self, message: &Message) {
        if let Err(e) = self.store.append_message(self.id, message).await {
            tracing::error!(session = %self.id, error = %e, "failed to persist message");
        }
    }

    /// Appends a tool_use or tool_result message, retrying briefly, and
    /// fails the run when the row still cannot be written. Losing one of
    /// these rows breaks tool pairing in the stored history, and the next
    /// resume (`resume_safe_tail`) would then drop every message after the
    /// hole without a word.
    async fn persist_required(&self, message: &Message) -> Result<(), AgentError> {
        const ATTEMPTS: u32 = 3;
        let mut attempt = 1;
        loop {
            match self.store.append_message(self.id, message).await {
                Ok(_) => return Ok(()),
                Err(e) if attempt < ATTEMPTS => {
                    tracing::warn!(session = %self.id, attempt, error = %e, "retrying tool message persist");
                    tokio::time::sleep(Duration::from_millis(100) * attempt).await;
                    attempt += 1;
                }
                Err(e) => {
                    tracing::error!(session = %self.id, error = %e, "failed to persist tool message");
                    return Err(AgentError::Internal(format!(
                        "could not persist a tool message after {ATTEMPTS} attempts ({e}); \
                         the run stopped so the stored conversation stays resumable"
                    )));
                }
            }
        }
    }

    async fn record(&self, run: &AgentRunSummary) {
        let summary = self.to_summary(run);
        if let Err(_e) = self.store.record_run(&summary).await {}
    }

    fn to_summary(&self, run: &AgentRunSummary) -> agentos_session::RunSummary {
        agentos_session::RunSummary {
            run_id: run.run_id,
            session_id: self.id,
            model: run.model.clone(),
            turns: run.turns,
            tool_calls: run.tool_calls,
            input_tokens: run.usage.input_tokens,
            output_tokens: run.usage.output_tokens,
            cached_input_tokens: Some(run.usage.cached_input_tokens),
            state: run.state,
            started_at_ms: run.started_at_ms,
            finished_at_ms: now_ms(),
        }
    }
}

/// How a run starts.
enum Start<'a> {
    /// With what the person sent.
    With(&'a str, Vec<ContentBlock>),
    /// Again after a restart, with its own messages and what it saved.
    Again(Vec<Message>, Resumption),
}

/// What the loop knows of its run. Empty for a new run; one that goes on
/// after a restart gets it from its messages and from what it saved.
struct RunSoFar {
    /// Every tool-call id ever requested in this run; duplicates are
    /// rejected instead of re-executed (double side effects).
    seen_call_ids: HashSet<ToolCallId>,
    /// Skill bodies are large, stable for the duration of a run, and
    /// especially expensive after compaction. Loading the same skill
    /// twice is never useful work.
    loaded_skills: HashSet<String>,
    repeats: RepeatTracker,
    /// The message the run was started with.
    anchor: Option<MessageId>,
    started: std::time::SystemTime,
    /// An answer that is stored already, whose tool calls have no stored
    /// results yet or that ended the run.
    answer: Option<ModelResponse>,
    /// The saved calls of that answer.
    calls: HashMap<ToolCallId, Option<SavedResult>>,
    /// Calls that a restart cut off, by tool and arguments. Nobody knows
    /// what they did, so only a person may allow the same call again.
    uncertain: Vec<(String, serde_json::Value)>,
    /// Told to the model with its next request.
    note: Option<&'static str>,
    hooks: Option<Arc<RunHooks>>,
    extensions: extension::OfRun,
    aside: Aside,
}

/// So often a hook can make the model go on without a tool call in between.
const MOST_STOPS_BLOCKED: u32 = 8;

/// The hooks of a run, which show what they have to say as `events`.
fn hooks_of(policy: &RunToolPolicy, events: &EventSink) -> Option<Arc<RunHooks>> {
    let hooks = policy.hooks.clone()?;
    let events = events.clone();
    let tell = move |note: HookNote| -> futures::future::BoxFuture<'static, ()> {
        let events = events.clone();
        Box::pin(async move { emit(&events, AgentEvent::Hook(note)).await })
    };
    Some(Arc::new(RunHooks::new(hooks, Arc::new(tell))))
}

const RESTART_NOTE: &str = "<system-note>\nThe server restarted while you worked. You go on from \
     your last saved step. The background commands and subagents that you had started have ended, \
     some maybe before they were done.\n</system-note>";

/// The result of a call that started before a restart and has no saved end.
const INTERRUPTED: &str = "The server restarted while this call ran, so its result is unknown. It \
     may have partly run, and a command may still be running. Check what it did before you do it \
     again: the same call needs the person's approval now.";

impl RunSoFar {
    fn new(anchor: Option<MessageId>) -> Self {
        Self {
            seen_call_ids: HashSet::new(),
            loaded_skills: HashSet::new(),
            repeats: RepeatTracker::default(),
            anchor,
            started: finish_check::run_start(),
            answer: None,
            calls: HashMap::new(),
            uncertain: Vec::new(),
            note: None,
            hooks: None,
            extensions: extension::OfRun::default(),
            aside: Aside::default(),
        }
    }

    /// Takes the answer the run was cut off in out of `own`, its messages.
    fn after_restart(
        own: &mut Vec<Message>,
        mut saved: Resumption,
        registry: &ToolRegistry,
        stuck_call_threshold: u32,
    ) -> Self {
        let mut so_far = Self {
            started: saved.started_at,
            note: Some(RESTART_NOTE),
            ..Self::new(own.first().map(|message| message.id))
        };
        let results: HashMap<ToolCallId, ContentBlock> = own
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => {
                    Some((tool_use_id.clone(), block.clone()))
                }
                _ => None,
            })
            .collect();
        for block in own.iter().flat_map(|message| &message.content) {
            let ContentBlock::ToolUse { id, name, input } = block else {
                continue;
            };
            let tool = registry.get(name);
            if let Some(end) = saved.calls.get(id) {
                // It started, so a person had allowed any earlier one.
                so_far.is_certain(name, input);
                if end.is_none() && !tool.as_ref().is_some_and(|tool| tool.repeatable()) {
                    so_far.uncertain.push((name.clone(), input.clone()));
                }
            }
            let Some(result) = results.get(id) else {
                continue;
            };
            so_far.seen_call_ids.insert(id.clone());
            so_far
                .repeats
                .observe(stuck_call_threshold, name, input, result);
            if matches!(
                result,
                ContentBlock::ToolResult {
                    is_error: false,
                    ..
                }
            ) && let Some(tool) = tool
            {
                tool.resumed(input);
            }
        }
        so_far.loaded_skills = successful_skill_loads(own)
            .into_iter()
            .filter_map(|(_, _, input)| skill_request_key(input))
            .collect();
        if own
            .last()
            .is_some_and(|message| message.role == Role::Assistant)
        {
            let answer = own.pop().expect("the last message");
            let answer = ModelResponse {
                content: answer.content,
                stop_reason: saved.progress.stop_reason.unwrap_or(StopReason::Other),
                // Counted in the saved progress.
                usage: Usage::default(),
            };
            for (id, ..) in answer.tool_uses() {
                if let Some(end) = saved.calls.remove(&id) {
                    so_far.calls.insert(id, end);
                }
            }
            so_far.answer = Some(answer);
        }
        so_far
    }

    fn is_uncertain(&self, name: &str, input: &serde_json::Value) -> bool {
        let mut calls = self.uncertain.iter();
        calls.any(|(n, i)| n == name && without_about(n, i) == without_about(name, input))
    }

    /// The call is not one of those any more: a person has allowed it.
    fn is_certain(&mut self, name: &str, input: &serde_json::Value) {
        self.uncertain
            .retain(|(n, i)| n != name || without_about(n, i) != without_about(name, input));
    }
}

#[derive(Clone)]
struct AgentRunSummary {
    run_id: RunId,
    model: String,
    turns: u32,
    tool_calls: u32,
    usage: Usage,
    state: AgentState,
    started_at_ms: u64,
}

/// Epoch-milliseconds helper for run records.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Approximate token estimate of a plain text fragment.
///
/// Characters/4 heuristic: cheap, provider-independent, accurate enough for
/// budgeting. Not billing data.
fn estimate_tokens_text(text: &str) -> u64 {
    u64::try_from(text.chars().count() / 4).unwrap_or(u64::MAX)
}

/// Approximate conversation size ahead of the next model request.
fn estimate_conversation(messages: &[Message], system: Option<&str>) -> u64 {
    let mut total = system
        .map(estimate_tokens_text)
        .unwrap_or(0)
        .saturating_add(8);
    for message in messages {
        total = total.saturating_add(estimate_message(message));
    }
    total
}

/// Approximate size of one message.
fn estimate_message(message: &Message) -> u64 {
    let mut total = 4_u64;
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => {
                total = total.saturating_add(estimate_tokens_text(text));
            }
            ContentBlock::ToolUse { name, input, .. } => {
                total = total.saturating_add(estimate_tokens_text(name));
                total = total.saturating_add(estimate_tokens_text(&input.to_string()));
            }
            ContentBlock::ToolResult { content, .. } => {
                total = total.saturating_add(estimate_tokens_text(content));
            }
            // Images are billed-outside-context in this estimate;
            // they ride media paths to the provider directly.
            ContentBlock::Image { .. } => {
                total = total.saturating_add(800); // conservative image estimate
            }
        }
    }
    total
}

/// The request's copy of the conversation. `context` leads the text of
/// this run's user message (`anchor`), so the history before it and the
/// system prompt stay byte-identical across turns (provider prefix
/// caching) and no message is added or reordered. If compaction has
/// removed that message, the context joins the system prompt of this
/// request instead.
fn request_view(
    messages: &[Message],
    system: Option<&String>,
    anchor: Option<agentos_core::ids::MessageId>,
    context: Option<&str>,
) -> (Option<String>, Vec<Message>) {
    let mut messages = messages.to_vec();
    let Some(context) = context else {
        return (system.cloned(), messages);
    };
    if let Some(message) = anchor.and_then(|id| messages.iter_mut().find(|m| m.id == id)) {
        let first_text = message.content.iter_mut().find_map(|block| match block {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        });
        match first_text {
            Some(text) => *text = format!("{context}\n\n{text}"),
            None => message.content.insert(
                0,
                ContentBlock::Text {
                    text: context.to_owned(),
                },
            ),
        }
        return (system.cloned(), messages);
    }
    let system = match system {
        Some(system) => format!("{system}\n\n{context}"),
        None => context.to_owned(),
    };
    (Some(system), messages)
}

const MEMORY_OPEN: &str = "<conversation-memory>\n";
const MEMORY_CLOSE: &str = "\n</conversation-memory>\n\n";
/// Blocks the gateway used to store ahead of a memory block.
const LEADING_BLOCKS: [(&str, &str); 3] = [
    ("<task-contract>\n", "</task-contract>\n\n"),
    ("<bots>\n", "</bots>\n\n"),
    ("<persona>\n", "</persona>\n\n"),
];

/// `text` without the recalled-memory block that gateway turns stored in
/// front of the person's words before memory moved to the per-run context.
/// Only a block where the gateway put it counts: at the very start, or
/// right after the gateway's own leading blocks, and it ends at the first
/// closing tag. Words typed after it are never removed.
fn strip_stored_memory_block(text: &str) -> Option<String> {
    let start = if text.starts_with(MEMORY_OPEN) {
        0
    } else {
        if !LEADING_BLOCKS
            .iter()
            .any(|(open, _)| text.starts_with(open))
        {
            return None;
        }
        LEADING_BLOCKS
            .iter()
            .filter_map(|(_, close)| {
                text.find(&format!("{close}{MEMORY_OPEN}"))
                    .map(|at| at + close.len())
            })
            .min()?
    };
    let body = start + MEMORY_OPEN.len();
    let end = body + text[body..].find(MEMORY_CLOSE)? + MEMORY_CLOSE.len();
    Some(format!("{}{}", &text[..start], &text[end..]))
}

/// Removes stored memory blocks from the first text of each user message.
fn strip_stored_memory_blocks(history: &mut [Message]) {
    for message in history
        .iter_mut()
        .filter(|m| m.role == agentos_core::message::Role::User)
    {
        if let Some(ContentBlock::Text { text }) = message
            .content
            .iter_mut()
            .find(|block| matches!(block, ContentBlock::Text { .. }))
        {
            if let Some(stripped) = strip_stored_memory_block(text) {
                *text = stripped;
            }
        }
    }
}

/// About how many tokens each part of a request takes, without images.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextParts {
    /// The system prompt, with rules, skills and the list of MCP tools.
    pub instructions: u64,
    /// The definitions of the agent's own tools.
    pub tools: u64,
    /// What the person wrote, with attached files, or the summary.
    pub messages: u64,
    pub answers: u64,
    /// What the model gave to tools.
    pub calls: u64,
    pub results: u64,
}

impl ContextParts {
    pub fn total(&self) -> u64 {
        self.instructions + self.tools + self.conversation()
    }

    /// What a summary can take the place of.
    pub fn conversation(&self) -> u64 {
        self.messages + self.answers + self.calls + self.results
    }
}

/// A summary itself takes about 500 to 1000 tokens.
const WORTH_A_SUMMARY: u64 = 2_000;

/// Executes the model-tool-model loop.
#[derive(Clone)]
pub struct Executor {
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    permission: Arc<dyn PermissionPolicy>,
    approval: Arc<dyn ApprovalHandler>,
    workspace: std::path::PathBuf,
    system: Option<String>,
    model: String,
    config: ExecutionConfig,
    store: Option<Arc<dyn SessionStore>>,
    compactor: Option<Arc<dyn ContextCompactor>>,
    extensions: Option<Arc<dyn extension::Extensions>>,
    answered: extension::Answered,
}

impl Executor {
    /// The stored conversation as the next run reads it.
    async fn read_session(&self, session: SessionId) -> Result<Vec<Message>, AgentError> {
        let loading = |e| AgentError::Internal(format!("loading session: {e}"));
        let store = self.store.as_ref();
        let store =
            store.ok_or_else(|| AgentError::Internal("no session store is configured".into()))?;
        let mut history = store.load_messages(session).await.map_err(loading)?;
        crate::compaction::resume_safe_tail(&mut history);
        crate::compaction::drop_compacted(&mut history);
        strip_stored_memory_blocks(&mut history);
        Ok(history)
    }

    /// Stores a summary that stands for the conversation so far from the next
    /// run on, and returns what the conversation took before and takes now.
    /// `None` when a summary would save next to nothing.
    pub async fn compact_session(
        &self,
        session: SessionId,
        owner: bool,
    ) -> Result<Option<(ContextParts, ContextParts)>, AgentError> {
        let history = self.read_session(session).await?;
        let before = self.parts_of(&history);
        if before.conversation() < WORTH_A_SUMMARY {
            return Ok(None);
        }
        let model = crate::SummarizingCompactor::new(self.provider.clone(), self.model.clone());
        let origin = RequestOrigin { run: None, owner };
        let summary = model.summarize_all(&history, origin).await;
        let summary = summary.map_err(|e| AgentError::Internal(e.to_string()))?;
        let message = crate::compaction::compacted_message(&summary);
        let after = self.parts_of(std::slice::from_ref(&message));
        if after.conversation() >= before.conversation() {
            return Ok(None);
        }
        let store = self.store.as_ref().expect("read from it just now");
        let stored = store.append_message(session, &message).await;
        stored.map_err(|e| AgentError::Internal(format!("storing the summary: {e}")))?;
        Ok(Some((before, after)))
    }

    /// What fills the context of the next request in this session.
    pub async fn context_parts(
        &self,
        session: Option<SessionId>,
    ) -> Result<ContextParts, AgentError> {
        let history = match session {
            Some(session) => self.read_session(session).await?,
            None => Vec::new(),
        };
        Ok(self.parts_of(&history))
    }

    fn parts_of(&self, history: &[Message]) -> ContextParts {
        let mut parts = ContextParts {
            instructions: estimate_tokens_text(self.system.as_deref().unwrap_or_default()),
            ..ContextParts::default()
        };
        for tool in self.registry.definitions() {
            parts.tools += estimate_tokens_text(&tool.name)
                + estimate_tokens_text(&tool.description)
                + estimate_tokens_text(&tool.input_schema.to_string());
        }
        for message in history {
            for block in &message.content {
                match block {
                    ContentBlock::Text { text } => {
                        let of = match message.role {
                            agentos_core::message::Role::Assistant => &mut parts.answers,
                            _ => &mut parts.messages,
                        };
                        *of += estimate_tokens_text(text);
                    }
                    ContentBlock::ToolUse { input, .. } => {
                        parts.calls += estimate_tokens_text(&input.to_string());
                    }
                    ContentBlock::ToolResult { content, .. } => {
                        parts.results += estimate_tokens_text(content);
                    }
                    ContentBlock::Image { .. } => {}
                }
            }
        }
        parts
    }

    /// Lets extensions call their tools at fixed moments of every run.
    #[must_use]
    pub fn with_extensions(mut self, extensions: Option<Arc<dyn extension::Extensions>>) -> Self {
        self.extensions = extensions;
        self
    }

    /// What the calls of the extensions need; `None` without extensions.
    fn around_calls(
        &self,
        workspace: &std::path::Path,
        cancel: &CancellationToken,
        events: &EventSink,
        owner: bool,
    ) -> Option<extension::Around> {
        Some(extension::Around {
            extensions: self.extensions.clone()?,
            answered: self.answered.clone(),
            context: ToolContext {
                workspace: workspace.to_path_buf(),
                cancellation: cancel.child_token(),
                approval: None,
                caller: None,
                owner,
            },
            events: events.clone(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        permission: Arc<dyn PermissionPolicy>,
        approval: Arc<dyn ApprovalHandler>,
        workspace: std::path::PathBuf,
        system: Option<String>,
        model: String,
        config: ExecutionConfig,
        store: Option<Arc<dyn SessionStore>>,
        compactor: Option<Arc<dyn ContextCompactor>>,
    ) -> Self {
        Self {
            provider,
            registry,
            permission,
            approval,
            workspace,
            system,
            model,
            config,
            store,
            compactor,
            extensions: None,
            answered: extension::Answered::default(),
        }
    }

    /// Runs the agent loop for one user input.
    ///
    /// With a session store configured this creates a fresh durable session
    /// and returns its id in [`RunResult::session_id`]; resume with
    /// [`Executor::run_in_session`]. Without a store the run is ephemeral.
    ///
    /// Cancellation: cancelling the token aborts the run at the next await
    /// point; in-flight tools observe a child token via their
    /// [`ToolContext`].
    ///
    /// Events: when `events` is `Some`, every event is sent through the
    /// bounded channel (backpressure if the consumer is slow). A dropped
    /// consumer is tolerated; the run continues without observation.
    pub async fn run(
        &self,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
    ) -> Result<RunResult, AgentError> {
        self.run_with_approval(input, cancel, events, None).await
    }

    /// Like [`Executor::run`], with a per-run approval handler override.
    ///
    /// The override (when `Some`) replaces the executor-wide handler for
    /// `Decision::Ask` resolutions in this run only; other concurrent runs
    /// are unaffected. This is how external controllers (e.g. the HTTP
    /// server) correlate approvals with their own execution identity
    /// without rebuilding the executor.
    pub async fn run_with_approval(
        &self,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<RunResult, AgentError> {
        self.run_with_images(input, Vec::new(), cancel, events, approval)
            .await
    }

    /// Like [`Executor::run_with_approval`], with image content blocks
    /// attached to the user turn (multimodal input; every image rides
    /// the turn, nothing is persisted beyond the durable session log).
    pub async fn run_with_images(
        &self,
        input: &str,
        images: Vec<agentos_core::message::ContentBlock>,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<RunResult, AgentError> {
        self.run_with_images_and_policy(
            input,
            images,
            cancel,
            events,
            approval,
            RunToolPolicy::default(),
        )
        .await
    }

    /// Starts a run with per-run tool exposure controls.
    pub async fn run_with_images_and_policy(
        &self,
        input: &str,
        images: Vec<agentos_core::message::ContentBlock>,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
        tool_policy: RunToolPolicy,
    ) -> Result<RunResult, AgentError> {
        let session = match &self.store {
            None => None,
            Some(store) => {
                // Title from the first user input; long inputs truncate at a
                // character boundary.
                let title: String = input.trim_start().chars().take(80).collect();
                let id = store
                    .create_session(&title)
                    .await
                    .map_err(|e| AgentError::Internal(format!("creating session: {e}")))?;
                Some(SessionHandle {
                    store: store.clone(),
                    id,
                    stored: 0,
                })
            }
        };
        self.drive(
            session,
            Vec::new(),
            Start::With(input, images),
            cancel,
            events,
            approval,
            tool_policy,
        )
        .await
    }

    /// Continues an existing durable session with a new user input.
    pub async fn run_in_session(
        &self,
        session_id: SessionId,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
    ) -> Result<RunResult, AgentError> {
        self.run_in_session_with_approval(session_id, input, cancel, events, None)
            .await
    }

    /// Like [`Executor::run_in_session`], with a per-run approval handler
    /// override (see [`Executor::run_with_approval`]).
    pub async fn run_in_session_with_approval(
        &self,
        session_id: SessionId,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<RunResult, AgentError> {
        self.run_in_session_with_images(session_id, input, Vec::new(), cancel, events, approval)
            .await
    }

    /// Like [`Executor::run_in_session_with_approval`], with image
    /// content blocks attached to the user turn.
    pub async fn run_in_session_with_images(
        &self,
        session_id: SessionId,
        input: &str,
        images: Vec<agentos_core::message::ContentBlock>,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<RunResult, AgentError> {
        self.run_in_session_with_images_and_policy(
            session_id,
            input,
            images,
            cancel,
            events,
            approval,
            RunToolPolicy::default(),
        )
        .await
    }

    /// Continues a durable session with per-run tool exposure controls.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_in_session_with_images_and_policy(
        &self,
        session_id: SessionId,
        input: &str,
        images: Vec<agentos_core::message::ContentBlock>,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
        tool_policy: RunToolPolicy,
    ) -> Result<RunResult, AgentError> {
        let store = self
            .store
            .clone()
            .ok_or_else(|| AgentError::Internal("no session store is configured".into()))?;
        // Surface backend errors from loading; a missing session is fatal
        // for resume semantics, unlike transient persist failures.
        let history = store
            .load_messages(session_id)
            .await
            .map_err(|e| AgentError::Internal(format!("loading session: {e}")))?;
        // Recovery semantics (ADR 0013): a run interrupted between
        // persisting an assistant tool-use and its result leaves a
        // dangling pair at the tail; providers reject that on resume.
        // Trim to the last intact boundary instead of failing.
        let mut history = history;
        let stored = history.len();
        let dropped = crate::compaction::resume_safe_tail(&mut history);
        if dropped > 0 {
            tracing::warn!(
                session = %session_id,
                dropped,
                "dropped tail messages from an interrupted run to restore tool-use pairing"
            );
        }
        crate::compaction::drop_compacted(&mut history);
        strip_stored_memory_blocks(&mut history);
        self.drive(
            Some(SessionHandle {
                store,
                id: session_id,
                stored,
            }),
            history,
            Start::With(input, images),
            cancel,
            events,
            approval,
            tool_policy,
        )
        .await
    }

    /// Goes on with a run that a restart cut off, from what it saved (ADR
    /// 0055). `input` and `images` are those the run was started with; they
    /// are used only when it was cut off before it began.
    #[allow(clippy::too_many_arguments)]
    pub async fn resume_in_session(
        &self,
        session_id: SessionId,
        input: &str,
        images: Vec<agentos_core::message::ContentBlock>,
        saved: Resumption,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
        tool_policy: RunToolPolicy,
    ) -> Result<RunResult, AgentError> {
        let store = self
            .store
            .clone()
            .ok_or_else(|| AgentError::Internal("no session store is configured".into()))?;
        let mut history = store
            .load_messages(session_id)
            .await
            .map_err(|e| AgentError::Internal(format!("loading session: {e}")))?;
        let stored = history.len();
        let Some(began) = saved.began.filter(|began| *began < stored) else {
            // Starting from the beginning would repeat what the run did.
            if saved.progress.turns > 0 || !saved.calls.is_empty() {
                return Err(AgentError::Internal(
                    "this run cannot go on: its messages are not in the stored conversation".into(),
                ));
            }
            return self
                .run_in_session_with_images_and_policy(
                    session_id,
                    input,
                    images,
                    cancel,
                    events,
                    approval,
                    tool_policy,
                )
                .await;
        };
        let own = history.split_off(began);
        crate::compaction::resume_safe_tail(&mut history);
        crate::compaction::drop_compacted(&mut history);
        strip_stored_memory_blocks(&mut history);
        self.drive(
            Some(SessionHandle {
                store,
                id: session_id,
                stored,
            }),
            history,
            Start::Again(own, saved),
            cancel,
            events,
            approval,
            tool_policy,
        )
        .await
    }

    // The full run context (session, inputs, cancel, sinks, policy) —
    // kept flat so the call sites read as the pipeline itself.
    #[allow(clippy::too_many_arguments)]
    async fn drive(
        &self,
        session: Option<SessionHandle>,
        history: Vec<Message>,
        start: Start<'_>,
        cancel: CancellationToken,
        events: EventSink,
        approval_override: Option<Arc<dyn ApprovalHandler>>,
        tool_policy: RunToolPolicy,
    ) -> Result<RunResult, AgentError> {
        let run_id = RunId::new();
        // Dropped on every way out, also when this future is dropped.
        let _finished = RunFinished {
            provider: self.provider.as_ref(),
            run_id,
        };
        let started_at_ms = now_ms();
        let started_instant = Instant::now();
        let mut state = AgentState::Created;

        transition(&mut state, &events, run_id, AgentState::Ready).await?;
        agentos_core::metrics::global().run_started();
        emit(
            &events,
            AgentEvent::RunStarted {
                run_id,
                model: self.model.clone(),
            },
        )
        .await;
        transition(&mut state, &events, run_id, AgentState::Running).await?;

        let mut usage = Usage::default();
        let mut turn: u32 = 0;
        let mut tool_calls_total: u32 = 0;
        let mut final_text = String::new();

        // Tools with state of their own for this run end with it.
        let of_this_run = self.registry.for_run(run_id).map(|registry| Self {
            registry: Arc::new(registry),
            ..self.clone()
        });
        let this_run = of_this_run.as_ref().unwrap_or(self);

        let mut messages = history;
        let mut so_far = match start {
            Start::With(input, images) => {
                let user_message = if images.is_empty() {
                    Message::user_text(input)
                } else {
                    Message::user_multimodal(input.to_owned(), images)
                };
                if let Some(handle) = &session {
                    match &tool_policy.journal {
                        None => handle.persist(&user_message).await,
                        Some(journal) => {
                            journal.began(handle.stored).await.map_err(|e| {
                                AgentError::Internal(format!("saving where the run began: {e}"))
                            })?;
                            // Without it the run could not go on later.
                            handle.persist_required(&user_message).await?;
                        }
                    }
                }
                let so_far = RunSoFar::new(Some(user_message.id));
                messages.push(user_message);
                so_far
            }
            Start::Again(mut own, saved) => {
                turn = saved.progress.turns;
                usage = saved.progress.usage;
                let so_far = RunSoFar::after_restart(
                    &mut own,
                    saved,
                    &this_run.registry,
                    self.config.stuck_call_threshold,
                );
                tool_calls_total = so_far.seen_call_ids.len() as u32;
                messages.append(&mut own);
                so_far
            }
        };
        so_far.hooks = hooks_of(&tool_policy, &events);

        let outcome = this_run
            .drive_loop(
                &mut state,
                cancel,
                &events,
                run_id,
                &mut messages,
                &mut usage,
                &mut turn,
                &mut tool_calls_total,
                &mut final_text,
                &session,
                &mut so_far,
                approval_override,
                &tool_policy,
            )
            .await;
        so_far.extensions.stop().await;
        // Not an end of the run, so nothing below records one.
        if let Err(AgentError::Paused | AgentError::Cancelled) = &outcome
            && tool_policy.is_pausing()
        {
            return Err(AgentError::Paused);
        }

        agentos_core::metrics::global().execution_duration_millis(elapsed_ms(started_instant));

        let summary = AgentRunSummary {
            run_id,
            model: self.model.clone(),
            turns: turn,
            tool_calls: tool_calls_total,
            usage,
            state: if let Err(e) = &outcome {
                if e.is_cancellation() {
                    AgentState::Cancelled
                } else {
                    AgentState::Failed
                }
            } else {
                AgentState::Completed
            },
            started_at_ms,
        };

        match outcome {
            Ok(()) => {
                transition(&mut state, &events, run_id, AgentState::Completed).await?;
                if let Some(handle) = &session {
                    handle.record(&summary).await;
                }
                agentos_core::metrics::global().run_completed();
                emit(
                    &events,
                    AgentEvent::RunCompleted {
                        run_id,
                        usage,
                        turns: turn,
                    },
                )
                .await;
                Ok(RunResult {
                    run_id,
                    session_id: session.map(|handle| handle.id),
                    text: final_text,
                    usage,
                    turns: turn,
                    tool_calls: tool_calls_total,
                    final_state: state,
                })
            }
            Err(err) => {
                let terminal = if err.is_cancellation() {
                    AgentState::Cancelled
                } else {
                    AgentState::Failed
                };
                match state.transition(terminal) {
                    Ok(_) => {
                        // Legal: the state mirror is updated and the run
                        // result below carries the same outcome.
                    }
                    Err(e) => {
                        // Never panic on an illegal terminal transition —
                        // the Err return already carries the outcome — but
                        // never lose the illegality either.
                        tracing::error!(
                            from = ?e.from,
                            to = ?e.to,
                            run = %run_id,
                            "illegal terminal state transition; summary already reflects the outcome"
                        );
                    }
                }
                if let Some(handle) = &session {
                    handle.record(&summary).await;
                }
                let metrics = agentos_core::metrics::global();
                if err.is_cancellation() {
                    metrics.run_cancelled();
                    emit(&events, AgentEvent::RunCancelled { run_id }).await;
                } else {
                    metrics.run_failed();
                    emit(
                        &events,
                        AgentEvent::RunFailed {
                            run_id,
                            error: err.to_string(),
                        },
                    )
                    .await;
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_loop(
        &self,
        state: &mut AgentState,
        cancel: CancellationToken,
        events: &EventSink,
        run_id: RunId,
        messages: &mut Vec<Message>,
        usage: &mut Usage,
        turn: &mut u32,
        tool_calls_total: &mut u32,
        final_text: &mut String,
        session: &Option<SessionHandle>,
        so_far: &mut RunSoFar,
        approval_override: Option<Arc<dyn ApprovalHandler>>,
        tool_policy: &RunToolPolicy,
    ) -> Result<(), AgentError> {
        let origin = RequestOrigin {
            run: Some(run_id),
            owner: tool_policy.owner,
        };
        let workspace = tool_policy.workspace.as_deref().unwrap_or(&self.workspace);
        let mut system = self.system.clone();
        if self.config.project_rules {
            system = project_rules::with_root_rules(system, workspace);
        }
        if let Some(command) = &self.config.finish_check {
            let system = system.get_or_insert_default();
            system.push_str("\n\n");
            system.push_str(&finish_check::announcement(command));
        }
        let mut folder_rules = project_rules::FolderRules::default();
        let mut check_failures = 0;
        let mut stops_blocked = 0;
        let around = || self.around_calls(workspace, &cancel, events, tool_policy.owner);
        // What extensions look up for the message goes with it to the model
        // and is not stored. A run that goes on after a restart has it not.
        let asked = messages.last().filter(|m| Some(m.id) == so_far.anchor);
        let asked = asked.map(Message::text).filter(|text| !text.is_empty());
        let mut context = tool_policy.ephemeral_context.clone();
        if let (Some(asked), Some(around)) = (asked, around()) {
            let found = so_far.extensions.message(&asked, around).await;
            if !found.is_empty() {
                let texts = context.into_iter().chain(found);
                context = Some(texts.collect::<Vec<_>>().join("\n\n"));
            }
        }
        loop {
            if cancel.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            if tool_policy.is_pausing() {
                return Err(AgentError::Paused);
            }
            // Only the first round after a restart has an answer already. It
            // was counted when it arrived.
            let answered_before = so_far.answer.is_some();
            if !answered_before {
                *turn += 1;
                if let (Some(note), Some(last)) = (so_far.note.take(), messages.last_mut()) {
                    last.content.push(ContentBlock::Text { text: note.into() });
                }
            }
            if *turn > self.config.max_turns {
                return Err(AgentError::MaxTurns(self.config.max_turns));
            }
            // Token budget: checked here, ahead of compaction and the
            // request, so a run at its budget sends nothing more.
            if let Some(limit) = tool_policy.token_budget.filter(|_| !answered_before) {
                let used = usage.total();
                if used >= limit {
                    return Err(AgentError::TokenBudget { used, limit });
                }
            }

            // Context budget guard (ADR 0008): compact first when a
            // compactor is installed and the soft threshold is exceeded;
            // fail fast before sending a request the provider will reject.
            if let Some(limit) = self.config.max_context_tokens {
                let estimate = estimate_conversation(messages, system.as_deref());
                if let (Some(threshold), Some(compactor)) =
                    (self.config.compaction_threshold, self.compactor.as_ref())
                {
                    let budget = threshold.min(limit);
                    // Half the budget for recent turns leaves room for the
                    // first request, the summary and loaded skills.
                    let keep_last = keep_last_within_budget(
                        messages,
                        budget / 2,
                        self.config.compact_keep_last,
                        estimate_message,
                    );
                    // A latest message over the budget cannot be cut, so
                    // without this every later turn would pay for a summary
                    // that frees almost nothing.
                    let worthwhile = estimate > limit
                        || reclaimable_tokens(messages, keep_last, estimate_message) >= budget / 8;
                    if estimate > budget && worthwhile {
                        let compacted = tokio::select! {
                            () = cancel.cancelled() => return Err(AgentError::Cancelled),
                            compacted = compactor.compact_for(messages, keep_last, origin) => compacted,
                        }
                        .map_err(|e| AgentError::Internal(e.to_string()))?;
                        let compacted = retain_loaded_skills(messages, compacted);
                        if !pairing_is_intact(&compacted) {
                            return Err(AgentError::Internal(format!(
                                "compactor broke tool-use/result pairing: before={} messages, \
                                 after={} messages, keep_last={keep_last}",
                                messages.len(),
                                compacted.len(),
                            )));
                        }
                        let after = estimate_conversation(&compacted, system.as_deref());
                        agentos_core::metrics::global().compaction();
                        tracing::info!(
                            dropped = messages.len().saturating_sub(compacted.len()),
                            before = estimate,
                            after,
                            "context compacted"
                        );
                        emit(
                            events,
                            AgentEvent::ContextCompacted {
                                dropped: u32::try_from(
                                    messages.len().saturating_sub(compacted.len()),
                                )
                                .unwrap_or(u32::MAX),
                                estimate_before: estimate,
                                estimate_after: after,
                            },
                        )
                        .await;
                        *messages = compacted;
                        // A skill or bundled file that left the context may
                        // be loaded again; the once-per-run guard covers
                        // only what the model can still see.
                        let in_context: HashSet<String> = successful_skill_loads(messages)
                            .into_iter()
                            .filter_map(|(_, _, input)| skill_request_key(input))
                            .collect();
                        so_far.loaded_skills.retain(|key| in_context.contains(key));
                        // Rules of folders may have left the context too.
                        folder_rules = project_rules::FolderRules::default();
                        // Into the last message, which is the person's or
                        // holds tool results: a message of its own would put
                        // two of the same role in a row.
                        if let Some(last) = messages.last_mut() {
                            let state = self.registry.after_compaction().into_iter();
                            last.content
                                .extend(state.map(|text| ContentBlock::Text { text }));
                        }
                        // Re-measure post-compaction for the hard guard.
                        let estimate = estimate_conversation(messages, system.as_deref());
                        if estimate > limit {
                            return Err(AgentError::ContextOverflow { estimate, limit });
                        }
                    }
                }
                if estimate > limit {
                    return Err(AgentError::ContextOverflow { estimate, limit });
                }
            }

            emit(events, AgentEvent::TurnStarted { index: *turn }).await;

            let tools = self
                .registry
                .definitions()
                .into_iter()
                .filter(|definition| tool_policy.allows(&definition.name))
                .collect();
            let (request_system, request_messages) =
                request_view(messages, system.as_ref(), so_far.anchor, context.as_deref());
            let request = ModelRequest {
                model: self.model.clone(),
                system: request_system,
                messages: request_messages,
                tools,
                max_output_tokens: self.config.max_output_tokens,
                temperature: self.config.temperature,
                effort: tool_policy.effort,
            };

            // Midstream retry (v0.6.2b hardening): a mid-stream provider
            // failure before `Completed` re-requests the same turn. No
            // assistant message exists yet for the turn, so the re-request
            // is a faithful replay — the run API contract of
            // `RetryingProvider` ("the agent loop re-invokes") kept here,
            // where the whole request context is still in scope. Attempts
            // are bounded; cancellation and non-transient errors fail the
            // run immediately without wasting the budget.
            let metrics = agentos_core::metrics::global();
            let mut attempt: u32 = 0;
            let response: ModelResponse = 'request: loop {
                if let Some(answer) = so_far.answer.take() {
                    break answer;
                }
                attempt += 1;
                metrics.provider_request();
                // Raced against cancellation: establishment (including the
                // provider's own retries) can take a while, and a stop must
                // not wait for it.
                let established = tokio::select! {
                    _ = cancel.cancelled() => return Err(AgentError::Cancelled),
                    established = self.provider.complete_stream_for(request.clone(), origin) => established,
                };
                // An establishment error is final here: the provider layer
                // (`RetryingProvider`) already spent its own retry budget on
                // it, honoring `retry_after`. Retrying again would multiply
                // the attempts (5 x 5 requests for one 429).
                let mut stream = match established {
                    Ok(stream) => stream,
                    Err(e) => {
                        metrics.provider_error();
                        return Err(AgentError::from(e));
                    }
                };

                let mut deltas: u32 = 0;
                // Diverging consumer: its only exits are `return Err`,
                // `continue 'request` (retry), or breaking the outer
                // labeled loop with the completed response.
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(AgentError::Cancelled),
                        item = stream.next() => match item {
                            None => {
                                // Truncated stream: no terminal event. Treat
                                // exactly like a mid-stream transport death
                                // under the same bounded retry.
                                metrics.provider_error();
                                let err = AgentError::Internal(format!(
                                    "provider stream ended without a terminal event: \
                                     provider={} turn={} deltas={}",
                                    self.provider.name(),
                                    *turn,
                                    deltas,
                                ));
                                if attempt <= self.config.midstream_retry_attempts {
                                    warn_midstream_retry(self.provider.as_ref(), attempt, &err);
                                    midstream_wait(&cancel, attempt).await?;
                                    continue 'request;
                                }
                                return Err(err);
                            }
                            Some(Err(e)) => {
                                metrics.provider_error();
                                if midstream_retryable(&e)
                                    && attempt <= self.config.midstream_retry_attempts
                                {
                                    warn_midstream_retry(self.provider.as_ref(), attempt, &e);
                                    midstream_wait(&cancel, attempt).await?;
                                    continue 'request;
                                }
                                return Err(AgentError::from(e));
                            }
                            Some(Ok(ProviderEvent::TextDelta { text })) => {
                                deltas += 1;
                                emit(events, AgentEvent::ModelResponseChunk { text }).await;
                            }
                            Some(Ok(ProviderEvent::ThinkingDelta { text })) => {
                                emit(events, AgentEvent::ModelThinkingChunk { text }).await;
                            }
                            Some(Ok(ProviderEvent::FallbackModel { primary, model, error_class })) => {
                                emit(
                                    events,
                                    AgentEvent::ModelFallback {
                                        from: primary,
                                        to: model,
                                        error_class,
                                    },
                                )
                                .await;
                            }
                            Some(Ok(ProviderEvent::Completed(response))) => break 'request *response,
                            Some(Ok(_)) => {}
                        }
                    }
                }
            };

            usage.add(&response.usage);
            agentos_core::metrics::global()
                .tokens(response.usage.input_tokens, response.usage.output_tokens);
            let mut tool_uses = response.tool_uses();
            // A tool call that is the last block of a response cut by the
            // output token limit has incomplete arguments (providers close
            // the truncated JSON so it parses). Running it would act on a
            // truncated payload, for example write half a file and report
            // success, so it is answered with an error result instead.
            let cut_off_call = match response.content.last() {
                Some(ContentBlock::ToolUse { id, name, .. })
                    if response.stop_reason == StopReason::MaxTokens =>
                {
                    tool_uses.pop();
                    Some((id.clone(), name.clone()))
                }
                _ => None,
            };
            let assistant_message = Message::assistant(response.content);
            if let Some(handle) = session.as_ref().filter(|_| !answered_before) {
                if let Some(journal) = &tool_policy.journal {
                    let progress = RunProgress {
                        turns: *turn,
                        usage: *usage,
                        stop_reason: Some(response.stop_reason),
                    };
                    journal.answered(&progress).await.map_err(|e| {
                        AgentError::Internal(format!("saving the progress of the run: {e}"))
                    })?;
                }
                if tool_uses.is_empty() && cut_off_call.is_none() {
                    handle.persist(&assistant_message).await;
                } else {
                    handle.persist_required(&assistant_message).await?;
                }
            }
            messages.push(assistant_message);

            if tool_uses.is_empty() && cut_off_call.is_none() {
                // Truncation semantics (reliability hardening): a final
                // text-only response cut off by the output token limit is
                // never returned as silent success — the run fails with a
                // typed error so callers can retry with a larger budget.
                // Responses that still carry tool uses are not truncated
                // finals; the loop continues past their results.
                if response.stop_reason == StopReason::MaxTokens {
                    return Err(AgentError::MaxOutputTokens);
                }
                *final_text = messages.last().map(Message::text).unwrap_or_default();
                // Calls that went on for a message end with the run, so it
                // waits for them, and again reads what the person writes.
                if !so_far.aside.is_empty() {
                    let message_waiting = async {
                        match &tool_policy.steer {
                            Some(steer) => steer.message_waiting().await,
                            None => std::future::pending().await,
                        }
                    };
                    let pausing = async {
                        match &tool_policy.pause {
                            Some(pause) => pause.cancelled().await,
                            None => std::future::pending().await,
                        }
                    };
                    let first = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(AgentError::Cancelled),
                        _ = pausing => return Err(AgentError::Paused),
                        _ = message_waiting => None,
                        ended = so_far.aside.next() => ended,
                    };
                    let ended = first.into_iter().chain(so_far.aside.ended()).collect();
                    let (hooks, journal) = (so_far.hooks.as_ref(), tool_policy.journal.as_deref());
                    let texts = aside::results(ended, hooks, events, journal).await;
                    let written = tool_policy.steer.iter().flat_map(|steer| steer.drain());
                    let mut message = Message::user_text("");
                    message.content = texts
                        .into_iter()
                        .map(|text| ContentBlock::Text { text })
                        .chain(written.flat_map(Steered::into_blocks))
                        .collect();
                    if let Some(handle) = session {
                        handle.persist(&message).await;
                    }
                    messages.push(message);
                    continue;
                }
                if let Some(around) = around() {
                    let texts = so_far.extensions.last(around).await;
                    if cancel.is_cancelled() {
                        return Err(AgentError::Cancelled);
                    }
                    if !texts.is_empty() {
                        let message = Message::user_text(texts.join("\n\n"));
                        if let Some(handle) = session {
                            handle.persist(&message).await;
                        }
                        messages.push(message);
                        continue;
                    }
                }
                if let Some(command) = &self.config.finish_check {
                    if tool_policy.is_pausing() {
                        return Err(AgentError::Paused);
                    }
                    let checked = self
                        .run_finish_check(command, workspace, so_far.started, &cancel, events)
                        .await?;
                    let note = match checked {
                        None => None,
                        Some(Ok(())) => Some(finish_check::passed_note(command)),
                        Some(Err(output)) => {
                            check_failures += 1;
                            if check_failures < finish_check::MAX_FAILURES {
                                let message = Message::user_text(finish_check::failed_message(
                                    command,
                                    &output,
                                    check_failures,
                                ));
                                if let Some(handle) = session {
                                    handle.persist(&message).await;
                                }
                                messages.push(message);
                                continue;
                            }
                            Some(finish_check::gave_up_note(command))
                        }
                    };
                    if let Some(text) = note {
                        final_text.push_str(&text);
                        emit(events, AgentEvent::ModelResponseChunk { text }).await;
                    }
                }
                if let Some(hooks) = &so_far.hooks {
                    let event = HookEvent::Stop {
                        again: stops_blocked > 0,
                        said: final_text.clone(),
                    };
                    let outcome = tokio::select! {
                        () = cancel.cancelled() => return Err(AgentError::Cancelled),
                        outcome = hooks.at(&event) => outcome,
                    };
                    let why: Vec<String> =
                        outcome.block.into_iter().chain(outcome.context).collect();
                    let goes_on = !why.is_empty() && !outcome.end;
                    if goes_on && stops_blocked < MOST_STOPS_BLOCKED {
                        stops_blocked += 1;
                        let message = Message::user_text(hooks::for_model(&why.join("\n\n")));
                        if let Some(handle) = session {
                            handle.persist(&message).await;
                        }
                        messages.push(message);
                        continue;
                    }
                    if goes_on {
                        let note = HookNote {
                            event: "Stop".into(),
                            command: String::new(),
                            kind: HookNoteKind::Ended,
                            text: format!(
                                "The turn ends although a hook wants it to go on: that happened \
                                 {MOST_STOPS_BLOCKED} times in a row."
                            ),
                            call_id: None,
                        };
                        emit(events, AgentEvent::Hook(note)).await;
                    }
                }
                emit(
                    events,
                    AgentEvent::TurnCompleted {
                        index: *turn,
                        usage: *usage,
                    },
                )
                .await;
                return Ok(());
            }

            // Model requested tool calls: approve, execute, feed results back.
            if tool_policy.is_pausing() {
                return Err(AgentError::Paused);
            }
            stops_blocked = 0;
            transition(state, events, run_id, AgentState::WaitingForTool).await?;
            let round_started = finish_check::run_start();
            let mut results = self
                .process_tool_calls(
                    &tool_uses,
                    so_far,
                    state,
                    &cancel,
                    events,
                    run_id,
                    approval_override.clone(),
                    tool_policy,
                )
                .await?;
            *tool_calls_total += tool_uses.len() as u32;
            // The cut-off call is the last tool use, so its result goes last
            // and every tool use still gets its result in order.
            if let Some((id, name)) = cut_off_call {
                *tool_calls_total += 1;
                so_far.seen_call_ids.insert(id.clone());
                tracing::warn!(tool = %name, call_id = %id, "tool call cut off by the output token limit was not run");
                results.push(ContentBlock::ToolResult {
                    tool_use_id: id,
                    content: format!(
                        "This `{name}` call was not run: your response hit the output token limit \
                         ({} tokens) before its arguments were complete. Retry with a smaller \
                         payload, for example write a large file in several parts.",
                        self.config.max_output_tokens
                    ),
                    is_error: true,
                });
            }
            // Stuck-loop guard: the same call returning the same result again
            // and again is not progress. Note it once, stop on the next.
            let mut stuck_note = None;
            let mut stuck_stop = None;
            for ((_, name, input), result) in tool_uses.iter().zip(&results) {
                let threshold = self.config.stuck_call_threshold;
                match so_far.repeats.observe(threshold, name, input, result) {
                    Repeat::Fine => {}
                    Repeat::Nudge(count) => {
                        stuck_note = Some(format!(
                            "<system-note>\n`{name}` was called {count} times in a row with the same \
                             arguments and returned the same result each time, so repeating it is \
                             not making progress. Change the approach or answer with what you have. \
                             One more identical call stops this run.\n</system-note>"
                        ));
                    }
                    Repeat::Stop(count) => {
                        stuck_stop = Some(format!(
                            "tool `{name}` was called {count} times in a row with identical \
                             arguments and an identical result; the run stopped as stuck"
                        ));
                    }
                }
            }
            if self.config.project_rules {
                for ((_, _, input), result) in tool_uses.iter().zip(&mut results) {
                    let ContentBlock::ToolResult {
                        content,
                        is_error: false,
                        ..
                    } = result
                    else {
                        continue;
                    };
                    if let Some(rules) = folder_rules.new_for(workspace, input) {
                        content.push_str(&rules);
                    }
                }
            }
            let mut results_message = Message::tool_results(results);
            if let Some(text) = stuck_note {
                results_message.content.push(ContentBlock::Text { text });
            }
            let ended = so_far.aside.ended();
            let (hooks, journal) = (so_far.hooks.as_ref(), tool_policy.journal.as_deref());
            let late = aside::results(ended, hooks, events, journal).await;
            for text in self.registry.take_notices().into_iter().chain(late) {
                results_message.content.push(ContentBlock::Text { text });
            }
            if let Some(hooks) = &so_far.hooks {
                let texts = hooks.take_beside().into_iter();
                let blocks = texts.map(|text| ContentBlock::Text {
                    text: hooks::for_model(&text),
                });
                results_message.content.extend(blocks);
            }
            let may_change = |name: &String| {
                let tool = self.registry.get(name);
                tool.is_some_and(|tool| tool.side_effect() != SideEffect::ReadOnly)
            };
            if let Some(around) = around() {
                let mut changed = Vec::new();
                if tool_uses.iter().any(|(_, name, _)| may_change(name)) {
                    let folder = workspace.to_path_buf();
                    let found = tokio::task::spawn_blocking(move || {
                        finish_check::changed_files(&folder, round_started)
                    });
                    changed = found.await.unwrap_or_default();
                }
                let mut texts = so_far.extensions.round(changed, around).await;
                texts.extend(so_far.extensions.late().await);
                let blocks = texts.into_iter().map(|text| ContentBlock::Text { text });
                results_message.content.extend(blocks);
            }
            // Steer: messages the person sent meanwhile ride along with the
            // tool results, so the next request already sees them.
            if let Some(steer) = &tool_policy.steer {
                let written = steer.drain().into_iter();
                let blocks = written.flat_map(Steered::into_blocks);
                results_message.content.extend(blocks);
            }
            if let Some(handle) = session {
                handle.persist_required(&results_message).await?;
            }
            messages.push(results_message);
            // Stopped only after the results are stored, so the history
            // stays paired and resumable.
            if let Some(reason) = stuck_stop {
                return Err(AgentError::Stuck(reason));
            }
            emit(
                events,
                AgentEvent::TurnCompleted {
                    index: *turn,
                    usage: *usage,
                },
            )
            .await;
            let transitioned = transition(state, events, run_id, AgentState::Running).await;
            transitioned?;
            // Also only now, with the results stored.
            if so_far.hooks.as_ref().is_some_and(|hooks| hooks.ended()) {
                return Ok(());
            }
        }
    }

    /// Permission pass (sequential, so interactive approvals are ordered)
    /// followed by a bounded-concurrency execution pass. Duplicate
    /// tool-call ids are rejected before either pass. Every blocking
    /// permission/approval await races the run's cancellation token.
    #[allow(clippy::too_many_arguments)] // mirrors drive_loop's explicit plumbing
    async fn process_tool_calls(
        &self,
        calls: &[(ToolCallId, String, serde_json::Value)],
        so_far: &mut RunSoFar,
        state: &mut AgentState,
        cancel: &CancellationToken,
        events: &EventSink,
        run_id: RunId,
        approval_override: Option<Arc<dyn ApprovalHandler>>,
        tool_policy: &RunToolPolicy,
    ) -> Result<Vec<ContentBlock>, AgentError> {
        // A per-run override (installed by external controllers such as the
        // server execution supervisor) shadows the executor-wide handler.
        let approval: Arc<dyn ApprovalHandler> =
            approval_override.unwrap_or_else(|| self.approval.clone());
        enum Clearance {
            Run,
            Denied(String),
        }
        const CANCELLED_REASON: &str = "cancelled while awaiting approval";

        // Duplicate tool-call ids (issued on an earlier turn or earlier in
        // this same turn) are rejected up front: executing them again would
        // double side effects and emit a second result block for one
        // tool-use id. No permission check, no execution, no events — the
        // model only sees an error result for the rejected id.
        let mut results: Vec<Option<ContentBlock>> = vec![None; calls.len()];
        let mut fresh: Vec<(usize, &(ToolCallId, String, serde_json::Value))> =
            Vec::with_capacity(calls.len());
        let mut requested_skills = HashSet::new();
        for (index, call) in calls.iter().enumerate() {
            // Calls that a restart cut off: a saved result is used as it is,
            // and a call that had started runs again only when that does no
            // harm. The others go the normal way.
            let tool = self.registry.get(&call.1);
            let known = match so_far.calls.remove(&call.0) {
                Some(Some(result)) => {
                    if let Some(tool) = tool.filter(|_| !result.is_error) {
                        tool.resumed(&call.2);
                    }
                    Some(result)
                }
                Some(None) if !tool.is_some_and(|tool| tool.repeatable()) => Some(SavedResult {
                    content: INTERRUPTED.into(),
                    is_error: true,
                }),
                _ => None,
            };
            if let Some(SavedResult { content, is_error }) = known {
                so_far.seen_call_ids.insert(call.0.clone());
                results[index] = Some(ContentBlock::ToolResult {
                    tool_use_id: call.0.clone(),
                    content,
                    is_error,
                });
                continue;
            }
            let repeated_skill = call.1 == "load_skill"
                && skill_request_key(&call.2).is_some_and(|key| {
                    so_far.loaded_skills.contains(&key) || !requested_skills.insert(key)
                });
            if repeated_skill {
                results[index] = Some(ContentBlock::ToolResult {
                    tool_use_id: call.0.clone(),
                    content: "skill already loaded in this execution; continue using the existing instructions"
                        .into(),
                    is_error: true,
                });
            } else if so_far.seen_call_ids.insert(call.0.clone()) {
                fresh.push((index, call));
            } else {
                results[index] = Some(ContentBlock::ToolResult {
                    tool_use_id: call.0.clone(),
                    content: "duplicate tool_call id rejected".into(),
                    is_error: true,
                });
            }
        }

        // Permission pass (sequential, so interactive approvals are
        // ordered). Every blocking await is raced against the run's
        // cancellation token: an interrupted wait resolves as a typed
        // cancellation denial (with a `ToolCallResolved{approved:false}`
        // event for consumers), and the dropped handler future means a
        // resolution arriving after cancellation is never observed —
        // cancellation is idempotent, the tool cannot execute afterwards.
        let mut clearances: Vec<Clearance> = Vec::with_capacity(fresh.len());
        // What each call runs with: a hook can change it.
        let mut inputs: Vec<serde_json::Value> = Vec::with_capacity(fresh.len());
        for (_, (id, name, asked)) in &fresh {
            // Only for a call that could run as the model wrote it.
            let usable = tool_policy.allows(name)
                && self.registry.get(name).is_some_and(|tool| {
                    self.registry.validate(name, asked).is_ok()
                        && tool.validate_input(asked).is_ok()
                });
            let mut hooked = match so_far.hooks.as_ref().filter(|_| usable) {
                None => HookOutcome::default(),
                Some(hooks) => {
                    let call = HookedCall {
                        id: id.to_string(),
                        tool: name.clone(),
                        input: asked.clone(),
                    };
                    tokio::select! {
                        biased;
                        // The permission check below sees it too.
                        () = cancel.cancelled() => HookOutcome::default(),
                        outcome = hooks.before(&call) => outcome,
                    }
                }
            };
            inputs.push(hooked.input.take().unwrap_or_else(|| asked.clone()));
            let input = &inputs[inputs.len() - 1];
            emit(
                events,
                AgentEvent::ToolCallRequested {
                    call: ToolCallView::new(id.clone(), name.clone(), input.clone()),
                },
            )
            .await;

            if !tool_policy.allows(name) {
                let why = format!("tool `{name}` is not available for this run");
                emit(events, refused(id, &why)).await;
                clearances.push(Clearance::Denied(why));
                continue;
            }

            let preflight = match self.registry.get(name) {
                None => Err(ToolError::Execution(format!("unknown tool {name:?}"))),
                Some(tool) => self
                    .registry
                    .validate(name, input)
                    .and_then(|_| tool.validate_input(input)),
            };
            if let Err(error) = preflight {
                let why = error.to_string();
                emit(events, refused(id, &why)).await;
                clearances.push(Clearance::Denied(why));
                continue;
            }
            if let Some(why) = &hooked.block {
                let why = format!("denied by a hook: {why}");
                emit(events, refused(id, &why)).await;
                clearances.push(Clearance::Denied(why));
                continue;
            }

            let request = PermissionRequest {
                tool: name.clone(),
                input: input.clone(),
                side_effect: self
                    .registry
                    .get(name)
                    .map(|t| t.side_effect())
                    .unwrap_or(SideEffect::ExternalProcess),
                workspace: Some(
                    tool_policy
                        .workspace
                        .clone()
                        .unwrap_or_else(|| self.workspace.clone()),
                ),
                after_interruption: so_far.is_uncertain(name, asked),
                call_id: Some(id.to_string()),
            };
            let metrics = agentos_core::metrics::global();
            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                decision = self.permission.evaluate(&request) => Some(decision),
            };
            let decision = decision.map(|decision| {
                let decision = hooked.decide(decision);
                // A root or dangerous shell command always raises a card,
                // whatever the policy says about the shell, and so does a
                // call that may have run already.
                if decision == Decision::Allow
                    && (request.after_interruption
                        || tool_policy.card_tools.contains(name)
                        || agentos_tools::command_risk::needs_fresh_approval(name, input))
                {
                    Decision::Ask
                } else {
                    decision
                }
            });
            let clearance = match decision {
                // Cancellation won the race (also covers a cancel that
                // landed before evaluation began): resolve as a typed
                // cancellation denial so the run proceeds to its normal
                // cancellation exit. The dropped evaluate future cannot
                // resurrect.
                None => {
                    emit(
                        events,
                        AgentEvent::ToolCallResolved {
                            call_id: id.clone(),
                            approved: false,
                        },
                    )
                    .await;
                    Clearance::Denied(CANCELLED_REASON.into())
                }
                Some(Decision::Allow) => Clearance::Run,
                Some(Decision::Deny) => {
                    metrics.denied();
                    let why = "denied by permission policy";
                    emit(events, refused(id, why)).await;
                    Clearance::Denied(why.into())
                }
                Some(Decision::Ask) => {
                    // Sequential approvals within one tool pass share a
                    // single WaitingForApproval overlay: a second Ask on
                    // top of it is a no-op, not a re-entry.
                    if *state != AgentState::WaitingForApproval {
                        transition(state, events, run_id, AgentState::WaitingForApproval).await?;
                    }
                    metrics.approval_requested();
                    emit(
                        events,
                        AgentEvent::ToolApprovalRequested {
                            call: ToolCallView::new(id.clone(), name.clone(), input.clone()),
                        },
                    )
                    .await;
                    // Racing the approval handler against cancellation: on
                    // cancel the handler future is dropped, so a resolution
                    // arriving afterwards is never observed and can never
                    // execute the tool (cancellation stays idempotent).
                    // A message from the person ends the wait the same way:
                    // they are talking again, so the run reads it instead
                    // of sitting on a card they may not be looking at.
                    let message_waiting = async {
                        match &tool_policy.steer {
                            Some(steer) => steer.message_waiting().await,
                            None => std::future::pending().await,
                        }
                    };
                    let pausing = async {
                        match &tool_policy.pause {
                            Some(pause) => pause.cancelled().await,
                            None => std::future::pending().await,
                        }
                    };
                    let answer = async {
                        match &hooked.ask {
                            Some(why) => approval.request_from_person(&request, why).await,
                            None => approval.request_approval_outcome(&request).await,
                        }
                    };
                    let resolved = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        _ = pausing => return Err(AgentError::Paused),
                        _ = message_waiting => Some(None),
                        outcome = answer => Some(Some(outcome)),
                    };
                    emit(
                        events,
                        AgentEvent::ToolCallResolved {
                            call_id: id.clone(),
                            approved: resolved == Some(Some(ApprovalOutcome::Approved)),
                        },
                    )
                    .await;
                    match resolved {
                        Some(Some(ApprovalOutcome::Approved)) => {
                            so_far.is_certain(name, asked);
                            Clearance::Run
                        }
                        Some(Some(ApprovalOutcome::Denied)) => {
                            metrics.approval_denied();
                            Clearance::Denied("denied by user".into())
                        }
                        Some(Some(ApprovalOutcome::NoAnswer)) => {
                            metrics.approval_denied();
                            Clearance::Denied(
                                "not run: nobody answered the approval request in time".into(),
                            )
                        }
                        Some(None) => Clearance::Denied(
                            "not run: the person sent a new message while this call waited \
                             for approval. Read it and answer them before running more tools."
                                .into(),
                        ),
                        None => Clearance::Denied(CANCELLED_REASON.into()),
                    }
                }
            };
            clearances.push(clearance);
        }

        let runnable: Vec<(usize, (ToolCallId, String, serde_json::Value))> = fresh
            .iter()
            .zip(&clearances)
            .zip(inputs)
            .filter_map(|(((i, call), clearance), input)| match clearance {
                Clearance::Run => Some((*i, (call.0.clone(), call.1.clone(), input))),
                Clearance::Denied(reason) => {
                    results[*i] = Some(ContentBlock::ToolResult {
                        tool_use_id: call.0.clone(),
                        content: reason.clone(),
                        is_error: true,
                    });
                    None
                }
            })
            .collect();

        let workspace = tool_policy.workspace.as_deref().unwrap_or(&self.workspace);
        let approval = &approval;
        let hooks = so_far.hooks.as_ref();
        let aside = &so_far.aside;
        let mut executed = futures::stream::iter(runnable)
            .map(|(i, call)| async move {
                // The model chose this call before it could read the message,
                // which may change or stop just that. Looked at when the call
                // would start, so of many calls only those that already run
                // come before the message. A read does no harm.
                let reads = self
                    .registry
                    .get(&call.1)
                    .is_some_and(|tool| tool.side_effect() == SideEffect::ReadOnly);
                if !reads && tool_policy.steer.as_ref().is_some_and(|s| s.is_waiting()) {
                    let resolved = AgentEvent::ToolCallResolved {
                        call_id: call.0.clone(),
                        approved: false,
                    };
                    emit(events, resolved).await;
                    let not_run = ContentBlock::ToolResult {
                        tool_use_id: call.0,
                        content: "not run: the person sent a new message before this call \
                                  started. Read it together with what they asked before, then \
                                  call what is still right."
                            .into(),
                        is_error: true,
                    };
                    return (i, Some(not_run));
                }
                let done = self.execute_one(
                    &call,
                    cancel,
                    events,
                    workspace,
                    approval,
                    tool_policy,
                    hooks,
                    aside,
                );
                (i, done.await)
            })
            .buffer_unordered(self.config.tool_concurrency.max(1));

        let mut paused = false;
        while let Some((index, block)) = executed.next().await {
            paused |= block.is_none();
            results[index] = block;
        }
        if paused {
            // No results are stored: what each call did is in the journal.
            return Err(AgentError::Paused);
        }

        for (index, call) in calls.iter().enumerate() {
            if call.1 == "load_skill"
                && results[index].as_ref().is_some_and(|block| {
                    matches!(
                        block,
                        ContentBlock::ToolResult {
                            is_error: false,
                            ..
                        }
                    )
                })
            {
                if let Some(key) = skill_request_key(&call.2) {
                    so_far.loaded_skills.insert(key);
                }
            }
        }

        results
            .into_iter()
            .map(|slot| {
                slot.ok_or_else(|| {
                    AgentError::Internal("tool call did not produce a result".into())
                })
            })
            .collect()
    }

    /// Runs the finish check when the run changed files; `None` when it did
    /// not, and the output as the error when the check fails. It is shown
    /// like a shell call of the model, and the shell tool bounds its time,
    /// output and environment.
    async fn run_finish_check(
        &self,
        command: &str,
        workspace: &std::path::Path,
        run_started: std::time::SystemTime,
        cancel: &CancellationToken,
        events: &EventSink,
    ) -> Result<Option<Result<(), String>>, AgentError> {
        let folder = workspace.to_path_buf();
        let changed =
            tokio::task::spawn_blocking(move || finish_check::changed_since(&folder, run_started));
        if !changed.await.unwrap_or(true) {
            return Ok(None);
        }
        let Some(shell) = self.registry.get("shell") else {
            warn!("the finish check needs the shell tool, which this agent does not have");
            return Ok(None);
        };
        let call_id = format!("finish-check-{}", RunId::new());
        let input = serde_json::json!({ "command": command, "timeout_secs": 600 });
        let started = Instant::now();
        emit(
            events,
            AgentEvent::ToolCallRequested {
                call: ToolCallView::new(call_id.clone(), "shell", input.clone()),
            },
        )
        .await;
        let context = ToolContext {
            workspace: workspace.to_path_buf(),
            cancellation: cancel.child_token(),
            approval: None,
            caller: None,
            owner: false,
        };
        let outcome = tokio::select! {
            _ = cancel.cancelled() => return Err(AgentError::Cancelled),
            outcome = shell.execute(&input, &context) => outcome,
        };
        let event = match &outcome {
            Ok(output) => AgentEvent::ToolExecutionCompleted {
                call_id,
                duration_ms: elapsed_ms(started),
                output_bytes: output.content.len(),
            },
            Err(error) => AgentEvent::ToolExecutionFailed {
                call_id,
                error: error.to_string(),
            },
        };
        emit(events, event).await;
        match outcome {
            Ok(_) => Ok(Some(Ok(()))),
            Err(ToolError::Cancelled) => Err(AgentError::Cancelled),
            Err(error) => Ok(Some(Err(error.to_string()))),
        }
    }

    /// Executes a single tool call with schema validation, timeout, and
    /// cancellation. Failures become `is_error` tool results; the model sees
    /// them and can react. `None` when the run pauses: the call did not
    /// start, or was cut off when the time to finish it was over.
    #[allow(clippy::too_many_arguments)]
    async fn execute_one(
        &self,
        call: &(ToolCallId, String, serde_json::Value),
        cancel: &CancellationToken,
        events: &EventSink,
        workspace: &std::path::Path,
        approval: &Arc<dyn ApprovalHandler>,
        tool_policy: &RunToolPolicy,
        hooks: Option<&Arc<RunHooks>>,
        aside: &Aside,
    ) -> Option<ContentBlock> {
        let (id, name, input) = call;
        let started = Instant::now();
        if tool_policy.is_pausing() {
            return None;
        }

        emit(
            events,
            AgentEvent::ToolExecutionStarted {
                call_id: id.clone(),
                tool: name.clone(),
            },
        )
        .await;

        let journal = tool_policy.journal.as_deref();
        let mut saved_start = false;
        let mut goes_on = false;
        let outcome = match self.registry.get(name) {
            None => Err(ToolError::Execution(format!("unknown tool {name:?}"))),
            Some(tool) => match self.registry.validate(name, input) {
                Err(e) => Err(e),
                Ok(()) => 'run: {
                    if let Some(journal) = journal {
                        if let Err(error) = journal.started(id, name).await {
                            tracing::error!(tool = %name, call_id = %id, %error, "saving the start of a tool call");
                            break 'run Err(ToolError::Execution(
                                "not run: the start of this call could not be saved".into(),
                            ));
                        }
                        saved_start = true;
                    }
                    let ctx = ToolContext {
                        workspace: workspace.to_path_buf(),
                        cancellation: cancel.child_token(),
                        approval: Some(approval.clone()),
                        caller: tool_policy.caller.clone(),
                        owner: tool_policy.owner,
                    };
                    let heeds = tool_policy.steer.clone();
                    let heeds = heeds.filter(|_| !tool.waits_for_person());
                    let limit = tool.timeout();
                    let output = tool_policy.output.clone();
                    let (call, own_input) = (id.clone(), input.clone());
                    let (steer, hooks) = (heeds.clone(), hooks.cloned());
                    // Owns all it needs, so that it can go on beside the model.
                    let fut = async move {
                        let fut = tool.execute(&own_input, &ctx);
                        let fut = async {
                            match output {
                                Some(view) => {
                                    let leave = view.leave();
                                    let printed =
                                        Arc::new(move |bytes: &[u8]| view.printed(&call, bytes));
                                    agentos_tools::host::show_output(printed, leave, fut).await
                                }
                                None => fut.await,
                            }
                        };
                        let fut = async {
                            match steer {
                                Some(steer) => {
                                    let message: agentos_tools::host::MessageWaiting =
                                        Arc::new(move || {
                                            let steer = steer.clone();
                                            Box::pin(async move { steer.message_waiting().await })
                                        });
                                    agentos_tools::host::heeding_messages(message, fut).await
                                }
                                None => fut.await,
                            }
                        };
                        let fut = hooks::within(hooks, fut);
                        tokio::time::timeout(limit, fut)
                            .await
                            .unwrap_or(Err(ToolError::Timeout(limit)))
                    };
                    let Some(steer) = heeds else {
                        break 'run tokio::select! {
                            _ = cancel.cancelled() => Err(ToolError::Cancelled),
                            res = fut => res,
                        };
                    };
                    let mut task = AbortOnDropHandle::new(tokio::spawn(fut.in_current_span()));
                    let message = async {
                        tokio::join!(
                            steer.message_waiting(),
                            tokio::time::sleep(aside::MESSAGE_WAITS)
                        )
                    };
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(ToolError::Cancelled),
                        res = &mut task => aside::outcome(res),
                        _ = message => {
                            goes_on = true;
                            let call = HookedCall {
                                id: id.to_string(),
                                tool: name.clone(),
                                input: input.clone(),
                            };
                            Ok(ToolOutput::text(aside.add(call, started, task)))
                        }
                    }
                }
            },
        };

        // One duration sample per execution attempt, success or failure.
        let duration_ms = elapsed_ms(started);
        let metrics = agentos_core::metrics::global();
        metrics.tool_duration_millis(duration_ms);

        // What a cancelled call did is unknown, so it gets no saved result.
        let cancelled = matches!(outcome, Err(ToolError::Cancelled));
        if cancelled && tool_policy.is_pausing() {
            return None;
        }
        // A call that goes on has ended for nobody but the model.
        let save_result = saved_start && !cancelled && !goes_on;
        let (mut content, is_error) = match outcome {
            Ok(output) if goes_on => (output.content, false),
            Ok(output) => {
                metrics.tool_call(false);
                emit(
                    events,
                    AgentEvent::ToolExecutionCompleted {
                        call_id: id.clone(),
                        duration_ms,
                        output_bytes: output.content.len(),
                    },
                )
                .await;
                // Known secret values are masked here, the one point every
                // tool result passes on its way to the model, the session
                // store and the chat.
                (agentos_core::secrets::redact_owned(output.content), false)
            }
            Err(err) => {
                // A failed command carries its stdout and stderr in the error.
                let error = agentos_core::secrets::redact_owned(err.to_string());
                tracing::warn!(tool = %name, %error, "tool execution failed");
                metrics.tool_call(true);
                emit(
                    events,
                    AgentEvent::ToolExecutionFailed {
                        call_id: id.clone(),
                        error: error.clone(),
                    },
                )
                .await;
                (error, true)
            }
        };
        // The hooks see the result of a call that goes on when it ends.
        if let Some(hooks) = hooks.filter(|_| !cancelled && !goes_on) {
            let call = HookedCall {
                id: id.to_string(),
                tool: name.clone(),
                input: input.clone(),
            };
            let result = match is_error {
                true => Err(content.clone()),
                false => Ok(content.clone()),
            };
            tokio::select! {
                () = cancel.cancelled() => {}
                (instead, added) = hooks.after(call, result, duration_ms) => {
                    if let Some(instead) = instead {
                        content = instead;
                    }
                    for text in added {
                        content.push_str("\n\n");
                        content.push_str(&text);
                    }
                }
            }
        }
        if let Some(journal) = journal.filter(|_| save_result) {
            // The run goes on: after a crash the call then counts as one
            // whose outcome is unknown, never as one that did not run.
            if let Err(error) = journal.finished(id, &content, is_error).await {
                tracing::error!(tool = %name, call_id = %id, %error, "saving the result of a tool call");
            }
        }
        Some(ContentBlock::ToolResult {
            tool_use_id: id.clone(),
            content,
            is_error,
        })
    }
}

fn skill_request_key(input: &serde_json::Value) -> Option<String> {
    let name = input.get("name")?.as_str()?;
    let resource = input
        .get("resource")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("SKILL.md");
    Some(format!("{name}:{resource}"))
}

pub(crate) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(crate) async fn emit(events: &EventSink, event: AgentEvent) {
    if let Some(sender) = events {
        // Bounded channel: awaits when the consumer is slow (backpressure).
        // A dropped consumer is fine; observation is best-effort.
        let _ = sender.send(event).await;
    }
}
