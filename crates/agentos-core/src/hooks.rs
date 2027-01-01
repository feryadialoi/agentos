//! Hooks: what the person has run at fixed moments of a session. This is the
//! contract; reading the configuration and running the commands is the part
//! of whoever implements [`Hooks`].

use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::permission::Decision;

/// A tool call as hooks see it.
#[derive(Debug, Clone, PartialEq)]
pub struct HookedCall {
    pub id: String,
    /// The name of the tool here, or `mcp__<server>__<tool>`.
    pub tool: String,
    pub input: Value,
}

/// The moments, with what is known at each.
#[derive(Debug, Clone, PartialEq)]
pub enum HookEvent {
    /// `startup` or `resume`.
    SessionStart {
        source: &'static str,
    },
    UserPromptSubmit {
        prompt: String,
    },
    PreToolUse(HookedCall),
    /// A card asks the person about this call. A hook may answer for them.
    PermissionRequest(HookedCall),
    PostToolUse {
        call: HookedCall,
        result: String,
        duration_ms: u64,
    },
    PostToolUseFailure {
        call: HookedCall,
        error: String,
        duration_ms: u64,
    },
    /// The model is done. `again`: it went on before because of this hook.
    Stop {
        again: bool,
        said: String,
    },
    /// The person is needed: `permission_prompt` or `idle_prompt`.
    Notification {
        kind: &'static str,
        message: String,
    },
    SessionEnd {
        reason: &'static str,
    },
}

/// Why the person sees something of a hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookNoteKind {
    /// It stopped something, for this reason.
    Blocked,
    /// It ended the turn.
    Ended,
    /// It did not work. Nothing was stopped by that.
    Failed,
    /// It says this to the person.
    Message,
    /// An escape sequence for the terminal, such as a desktop notification.
    Terminal,
}

/// What the person sees of a hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookNote {
    /// The name of the event.
    pub event: String,
    pub command: String,
    pub kind: HookNoteKind,
    pub text: String,
    /// The call of the model that it stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

/// What all hooks of one moment say together.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookOutcome {
    /// Stops the call or the message, or makes the model go on at the end.
    /// After a call it is only told to the model.
    pub block: Option<String>,
    /// The person has to decide about the call, for this reason.
    pub ask: Option<String>,
    /// The person need not be asked about the call.
    pub allow: bool,
    /// Replaces the input of the call.
    pub input: Option<Value>,
    /// Replaces the result of the call.
    pub result: Option<String>,
    /// For the model.
    pub context: Vec<String>,
    /// The turn ends here.
    pub end: bool,
    pub notes: Vec<HookNote>,
}

impl HookOutcome {
    /// What becomes of a call about which the rules say `rules`. A hook can
    /// be stricter than them, and only spares the person a question.
    pub fn decide(&self, rules: Decision) -> Decision {
        if self.block.is_some() || rules == Decision::Deny {
            Decision::Deny
        } else if self.ask.is_some() {
            Decision::Ask
        } else if self.allow {
            Decision::Allow
        } else {
            rules
        }
    }
}

/// The hooks of one session.
#[async_trait::async_trait]
pub trait Hooks: Send + Sync + Debug {
    /// Runs those of this moment. Dropping the future stops them.
    async fn run(&self, event: &HookEvent) -> HookOutcome;

    /// A shell file that commands of the agent read before they run.
    fn env_file(&self) -> Option<PathBuf> {
        None
    }
}

/// Shows a note to the person.
pub type Tell = Arc<dyn Fn(HookNote) -> BoxFuture<'static, ()> + Send + Sync>;

/// The hooks during one run of the model.
pub struct RunHooks {
    hooks: Arc<dyn Hooks>,
    tell: Tell,
    ended: AtomicBool,
    /// For the model, with the next tool results.
    beside: Mutex<Vec<String>>,
}

impl Debug for RunHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunHooks")
            .field("hooks", &self.hooks)
            .finish_non_exhaustive()
    }
}

impl RunHooks {
    pub fn new(hooks: Arc<dyn Hooks>, tell: Tell) -> Self {
        Self {
            hooks,
            tell,
            ended: AtomicBool::new(false),
            beside: Mutex::default(),
        }
    }

    /// Runs the hooks of this moment and shows what the person has to see.
    pub async fn at(&self, event: &HookEvent) -> HookOutcome {
        let mut outcome = self.hooks.run(event).await;
        for mut note in std::mem::take(&mut outcome.notes) {
            if let (HookEvent::PreToolUse(call), HookNoteKind::Blocked) = (event, note.kind) {
                note.call_id = Some(call.id.clone());
            }
            (self.tell)(note).await;
        }
        if outcome.end {
            self.ended.store(true, Ordering::SeqCst);
        }
        outcome
    }

    /// Before a call. What the hooks add for the model is kept for
    /// [`RunHooks::take_beside`].
    pub async fn before(&self, call: &HookedCall) -> HookOutcome {
        let mut outcome = self.at(&HookEvent::PreToolUse(call.clone())).await;
        self.beside().append(&mut outcome.context);
        outcome
    }

    /// After a call, with its result or its error. Returns what replaces the
    /// result, and what is added to it.
    pub async fn after(
        &self,
        call: HookedCall,
        result: Result<String, String>,
        duration_ms: u64,
    ) -> (Option<String>, Vec<String>) {
        let event = match result {
            Ok(result) => HookEvent::PostToolUse {
                call,
                result,
                duration_ms,
            },
            Err(error) => HookEvent::PostToolUseFailure {
                call,
                error,
                duration_ms,
            },
        };
        let outcome = self.at(&event).await;
        let added = outcome.block.into_iter().chain(outcome.context);
        (outcome.result, added.map(|text| for_model(&text)).collect())
    }

    /// Keeps `texts` for the model until the next tool results.
    pub fn put_beside(&self, texts: Vec<String>) {
        self.beside().extend(texts);
    }

    pub fn take_beside(&self) -> Vec<String> {
        std::mem::take(&mut *self.beside())
    }

    fn beside(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.beside.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a hook ended the turn.
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    pub fn env_file(&self) -> Option<PathBuf> {
        self.hooks.env_file()
    }

    /// The same hooks for the calls of a subagent of this run.
    pub fn for_subagent(self: &Arc<Self>) -> Arc<dyn Hooks> {
        Arc::new(OfSubagent(self.clone()))
    }
}

/// Only the hooks of tool calls: the end of a subagent is not the end of the
/// turn. The person sees its notes in the conversation they are in.
#[derive(Debug)]
struct OfSubagent(Arc<RunHooks>);

#[async_trait::async_trait]
impl Hooks for OfSubagent {
    async fn run(&self, event: &HookEvent) -> HookOutcome {
        match event {
            HookEvent::PreToolUse(_)
            | HookEvent::PostToolUse { .. }
            | HookEvent::PostToolUseFailure { .. } => {}
            _ => return HookOutcome::default(),
        }
        let mut outcome = self.0.hooks.run(event).await;
        for note in std::mem::take(&mut outcome.notes) {
            (self.0.tell)(note).await;
        }
        outcome
    }

    fn env_file(&self) -> Option<PathBuf> {
        self.0.env_file()
    }
}

/// How the text of a hook starts where the model reads it.
pub const FOR_MODEL: &str = "<hook>\n";

/// `text` of a hook as the model gets it.
pub fn for_model(text: &str) -> String {
    // Nothing in the text can end the block.
    let text = text.replace("</hook", "<\\/hook");
    format!("{FOR_MODEL}{}\n</hook>", text.trim())
}

tokio::task_local! {
    static CURRENT: Arc<RunHooks>;
}

/// Runs `call`, a tool call, where [`current`] finds `hooks`.
pub async fn within<F: Future>(hooks: Option<Arc<RunHooks>>, call: F) -> F::Output {
    match hooks {
        Some(hooks) => CURRENT.scope(hooks, call).await,
        None => call.await,
    }
}

/// The hooks of the run whose tool call this task runs.
pub fn current() -> Option<Arc<RunHooks>> {
    CURRENT.try_with(Clone::clone).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: hooks.R-012
    // spec: hooks.R-013
    #[test]
    fn a_hook_is_never_weaker_than_a_rule_that_denies() {
        let allow = HookOutcome {
            allow: true,
            ..HookOutcome::default()
        };
        assert_eq!(allow.decide(Decision::Ask), Decision::Allow);
        assert_eq!(allow.decide(Decision::Deny), Decision::Deny);
        let ask = HookOutcome {
            ask: Some("look".into()),
            ..allow
        };
        assert_eq!(ask.decide(Decision::Allow), Decision::Ask);
        let deny = HookOutcome {
            block: Some("no".into()),
            ..ask
        };
        assert_eq!(deny.decide(Decision::Allow), Decision::Deny);
        let silent = HookOutcome::default();
        assert_eq!(silent.decide(Decision::Ask), Decision::Ask);
    }
}
