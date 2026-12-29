//! What the server saves of a run so that it can go on after a restart
//! (ADR 0055): how the run was started, and every tool call as it starts and
//! ends. Both are deleted in the transaction that ends the run.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use agentos::RunToolPolicy;
use agentos_core::ids::ToolCallId;
use agentos_core::message::ContentBlock;
use agentos_core::run_journal::{Resumption, RunJournal, RunProgress, SavedResult};
use agentos_core::tool::ToolCaller;

use crate::api::RunStatus;
use crate::budgets::UsageAccount;
use crate::persist::{ExecutionStore, UnfinishedRun};

/// Raised when an older record can no longer be read as it is.
const VERSION: u32 = 1;

/// How a run was started. Its input text, session and principal are in the
/// `executions` row.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedRun {
    version: u32,
    pub images: Vec<ContentBlock>,
    pub required_files: Vec<PathBuf>,
    pub usage_account: Option<UsageAccount>,
    allowed_tools: Option<BTreeSet<String>>,
    workspace: Option<PathBuf>,
    caller: Option<ToolCaller>,
    ephemeral_context: Option<String>,
    token_budget: Option<u64>,
    card_tools: BTreeSet<String>,
    owner: bool,
    unattended: bool,
    /// Where the answer of a Discord turn goes.
    #[serde(default)]
    pub delivery: Option<ChatDelivery>,
}

/// Everything needed to follow a Discord turn to its answer, for a process
/// that did not see the message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChatDelivery {
    pub conversation_key: String,
    /// The message that is answered, and the channel it is in.
    pub message_id: String,
    pub raw_channel: String,
    pub parent_channel: String,
    pub thread_id: Option<String>,
    /// Where the answer is posted.
    pub surface: String,
    pub author_id: String,
    pub guild_id: Option<String>,
    pub installation_id: String,
    pub principal_id: String,
    /// Another bot wrote the message.
    pub from_bot: bool,
    /// The file the turn must leave behind.
    pub expected_artifact: Option<PathBuf>,
    /// The reminder that started the turn.
    pub reminder: Option<i64>,
}

/// A call that a restart cut off and that may have done its work.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct UncertainCall {
    pub tool: String,
    pub input: serde_json::Value,
}

impl Eq for UncertainCall {}

impl SavedRun {
    pub fn new(
        policy: &RunToolPolicy,
        images: &[ContentBlock],
        required_files: &[PathBuf],
        usage_account: Option<&UsageAccount>,
        delivery: Option<ChatDelivery>,
    ) -> Self {
        // Without `..`, so that a new field of the policy does not compile
        // until it is decided here whether it is saved. A limit that is
        // forgotten would give a resumed run more rights than it had.
        let RunToolPolicy {
            allowed_tools,
            workspace,
            caller,
            ephemeral_context,
            token_budget,
            card_tools,
            owner,
            unattended,
            // Belong to the running process, which makes new ones.
            steer: _,
            journal: _,
            pause: _,
            output: _,
            // Only a local session chooses it, and no right depends on it.
            effort: _,
            // A server has none.
            hooks: _,
        } = policy.clone();
        Self {
            version: VERSION,
            images: images.to_vec(),
            required_files: required_files.to_vec(),
            usage_account: usage_account.cloned(),
            allowed_tools: allowed_tools.map(BTreeSet::from_iter),
            workspace,
            caller,
            ephemeral_context,
            token_budget,
            card_tools: BTreeSet::from_iter(card_tools),
            owner,
            unattended,
            delivery,
        }
    }

    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| format!("saving how a run started: {error}"))
    }

    pub fn from_json(json: &str) -> Result<Self, String> {
        let saved: Self = serde_json::from_str(json)
            .map_err(|error| format!("reading how a run started: {error}"))?;
        if saved.version != VERSION {
            return Err(format!(
                "a run was saved in format {}, this version reads {VERSION}",
                saved.version
            ));
        }
        Ok(saved)
    }

    /// The limits and rights the run started with.
    pub fn policy(&self) -> RunToolPolicy {
        RunToolPolicy {
            allowed_tools: self
                .allowed_tools
                .clone()
                .map(|names| names.into_iter().collect()),
            workspace: self.workspace.clone(),
            caller: self.caller.clone(),
            ephemeral_context: self.ephemeral_context.clone(),
            token_budget: self.token_budget,
            card_tools: self.card_tools.iter().cloned().collect(),
            owner: self.owner,
            unattended: self.unattended,
            steer: None,
            journal: None,
            pause: None,
            output: None,
            effort: None,
            hooks: None,
        }
    }
}

/// One saved tool call. Its arguments are in the conversation, under the
/// same call id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedStep {
    pub call_id: String,
    pub tool: String,
    /// The result and whether it is an error. `None` when the call started
    /// and its end was never saved, so nobody knows what it did.
    pub result: Option<(String, bool)>,
}

/// A run ends when it was cut off by this many crashes in a row and saved
/// no new step in between: it may be what crashes the server.
const MAX_CRASHES: u32 = 3;

/// Nobody expects work to start again by itself after this long.
const MAX_AGE_MS: u64 = 60 * 60 * 1000;

/// Whether a run is a turn of a Discord conversation.
pub fn is_chat(principal: &str) -> bool {
    principal.starts_with("gateway:")
}

/// An unfinished run that goes on.
#[derive(Debug)]
pub struct GoingOn {
    pub run: UnfinishedRun,
    pub saved: SavedRun,
    /// Crashes in a row, the latest one included.
    pub crashes: u32,
    /// Takes follow-ups of the person while it runs.
    pub steer: Option<Arc<agentos::SteerQueue>>,
}

/// Decides at the start of the server whether a run goes on; otherwise says
/// why not. `serves` tells whether a bot of this server answers in a
/// conversation.
pub fn goes_on(
    run: &UnfinishedRun,
    now_ms: u64,
    serves: impl Fn(&str) -> bool,
) -> Result<GoingOn, String> {
    if run.row.status == RunStatus::Cancelling {
        return Err("it was being cancelled".into());
    }
    let record = run.record.as_deref();
    let saved = SavedRun::from_json(record.ok_or("how it started was not saved")?)?;
    match &saved.delivery {
        Some(delivery) if !serves(&delivery.conversation_key) => {
            return Err("its bot is not configured any more".into());
        }
        None if is_chat(&run.principal) => {
            return Err("where its answer goes was not saved".into());
        }
        _ => {}
    }
    // A planned stop leaves no run `running`.
    let crashed = run.row.status == RunStatus::Running;
    let before = if run.steps() > run.crash_mark {
        0
    } else {
        run.crashes
    };
    let crashes = before + u32::from(crashed);
    if crashes >= MAX_CRASHES {
        return Err(format!(
            "it was cut off {crashes} times in a row without a new step"
        ));
    }
    let waits_for_a_person = run.row.status == RunStatus::WaitingPermission;
    if !waits_for_a_person && now_ms.saturating_sub(run.last_ms) > MAX_AGE_MS {
        return Err("it was cut off more than an hour ago".into());
    }
    Ok(GoingOn {
        run: run.clone(),
        saved,
        crashes,
        steer: None,
    })
}

/// The calls of a run that started, have no result and are not harmless to
/// run twice. `repeatable` tells which tools are.
pub async fn uncertain_calls(
    run: &UnfinishedRun,
    store: &ExecutionStore,
    sessions: &dyn agentos::session::SessionStore,
    repeatable: impl Fn(&str) -> bool,
) -> Result<Vec<UncertainCall>, String> {
    let mut steps = store.run_steps(&run.row.id).await?;
    steps.retain(|step| step.result.is_none() && !repeatable(&step.tool));
    if steps.is_empty() {
        return Ok(Vec::new());
    }
    let session = crate::supervisor::parse_session_id(&run.row.session_id);
    let messages = sessions
        .load_messages(session)
        .await
        .map_err(|error| format!("reading the conversation of a run: {error}"))?;
    let input_of = |call: &str| {
        let blocks = messages.iter().rev().flat_map(|message| &message.content);
        blocks.into_iter().find_map(|block| match block {
            ContentBlock::ToolUse { id, input, .. } if id == call => Some(input.clone()),
            _ => None,
        })
    };
    Ok(steps
        .into_iter()
        .map(|step| UncertainCall {
            input: input_of(&step.call_id).unwrap_or_default(),
            tool: step.tool,
        })
        .collect())
}

/// What the runtime needs to go on with `run`.
pub fn resumption(run: &UnfinishedRun, steps: Vec<SavedStep>) -> Resumption {
    let started_ms = run.row.started_ms.unwrap_or(run.row.created_ms);
    Resumption {
        began: run.began.map(|began| began as usize),
        progress: run.progress,
        calls: steps
            .into_iter()
            .map(|step| {
                let result = step
                    .result
                    .map(|(content, is_error)| SavedResult { content, is_error });
                (step.call_id, result)
            })
            .collect(),
        started_at: std::time::UNIX_EPOCH + std::time::Duration::from_millis(started_ms),
    }
}

/// Saves the tool calls of one execution.
pub struct StoreJournal {
    store: Arc<ExecutionStore>,
    execution_id: String,
}

impl StoreJournal {
    pub fn new(store: Arc<ExecutionStore>, execution_id: String) -> Self {
        Self {
            store,
            execution_id,
        }
    }
}

impl std::fmt::Debug for StoreJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreJournal")
            .field("execution_id", &self.execution_id)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl RunJournal for StoreJournal {
    async fn began(&self, position: usize) -> Result<(), String> {
        self.store.run_began(&self.execution_id, position).await
    }

    async fn answered(&self, progress: &RunProgress) -> Result<(), String> {
        self.store.run_answered(&self.execution_id, progress).await
    }

    async fn started(&self, call: &ToolCallId, tool: &str) -> Result<(), String> {
        self.store
            .start_step(&self.execution_id, call.as_ref(), tool)
            .await
    }

    async fn finished(
        &self,
        call: &ToolCallId,
        content: &str,
        is_error: bool,
    ) -> Result<(), String> {
        self.store
            .finish_step(&self.execution_id, call.as_ref(), content, is_error)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: durable-execution.R-003
    #[test]
    fn a_saved_run_comes_back_with_the_same_rights_and_limits() {
        let policy = RunToolPolicy::allow_only(["read_file", "shell"])
            .with_workspace("/work/site")
            .with_caller(ToolCaller {
                installation_id: "app".into(),
                principal_id: "member".into(),
                guild_id: Some("guild".into()),
                user_id: Some("42".into()),
                conversation: Some("channel".into()),
            })
            .with_ephemeral_context("recalled memory")
            .with_token_budget(9_000)
            .with_card_tools(["memory_forget"])
            .with_owner(true)
            .with_unattended(true);
        let images = [ContentBlock::Image {
            media_type: "image/png".into(),
            data: vec![1, 2, 3],
        }];
        let account = UsageAccount::for_caller("orbi", "42", "member");
        let delivery = delivery("discord:dm:42");
        let saved = SavedRun::new(
            &policy,
            &images,
            &["out.html".into()],
            Some(&account),
            Some(delivery.clone()),
        );

        let read = SavedRun::from_json(&saved.to_json().expect("json")).expect("read back");

        assert_eq!(read, saved);
        assert_eq!(read.images, images);
        assert_eq!(read.usage_account, Some(account));
        assert_eq!(read.delivery, Some(delivery));
        // The same policy again, compared field by field through its text;
        // sets are compared apart, because their order is not fixed.
        let again = read.policy();
        assert_eq!(again.allowed_tools, policy.allowed_tools);
        assert_eq!(again.card_tools, policy.card_tools);
        assert_eq!(again.workspace, policy.workspace);
        assert_eq!(again.caller, policy.caller);
        assert_eq!(again.ephemeral_context, policy.ephemeral_context);
        assert_eq!(again.token_budget, policy.token_budget);
        assert!(again.owner && again.unattended);
    }

    fn delivery(conversation_key: &str) -> ChatDelivery {
        ChatDelivery {
            conversation_key: conversation_key.into(),
            message_id: "1".into(),
            raw_channel: "2".into(),
            parent_channel: "3".into(),
            thread_id: Some("2".into()),
            surface: "2".into(),
            author_id: "42".into(),
            guild_id: Some("4".into()),
            installation_id: "app".into(),
            principal_id: "member".into(),
            from_bot: true,
            expected_artifact: Some("out.html".into()),
            reminder: Some(7),
        }
    }

    // spec: durable-execution.R-002
    #[test]
    fn a_discord_run_goes_on_only_with_an_address_and_a_bot() {
        for (address, bot, expected) in [
            (Some("discord:dm:42"), "discord:dm:42", true),
            (Some("discord:dm:42"), "another", false),
            (None, "discord:dm:42", false),
        ] {
            let mut run = unfinished(RunStatus::Running);
            run.principal = "gateway:42".into();
            let policy = RunToolPolicy::default();
            let saved = SavedRun::new(&policy, &[], &[], None, address.map(delivery));
            run.record = Some(saved.to_json().expect("json"));
            let found = goes_on(&run, NOW, |key| key == bot).is_ok();
            assert_eq!(found, expected, "{address:?}, {bot}");
        }
    }

    const NOW: u64 = 10 * MAX_AGE_MS;

    fn unfinished(status: RunStatus) -> UnfinishedRun {
        let saved = SavedRun::new(&RunToolPolicy::default(), &[], &[], None, None);
        UnfinishedRun {
            row: crate::persist::ExecutionRow {
                id: "run".into(),
                session_id: "session".into(),
                status,
                model: None,
                input_text: "go".into(),
                error_class: None,
                error_message: None,
                cancel_reason: None,
                created_ms: 1,
                started_ms: Some(2),
                finished_ms: None,
                turns: None,
                tool_calls: None,
                input_tokens: None,
                output_tokens: None,
                working_directory: None,
            },
            principal: "local".into(),
            record: Some(saved.to_json().expect("json")),
            began: Some(0),
            progress: RunProgress::default(),
            results: 4,
            crashes: 0,
            crash_mark: 0,
            last_seq: 0,
            last_ms: NOW,
        }
    }

    // spec: durable-execution.R-014
    // spec: durable-execution.R-015
    #[test]
    fn only_crashes_without_a_new_step_are_counted() {
        // (status, crashes before, steps then, crashes now; there are 4 steps)
        for (status, before, mark, now) in [
            (RunStatus::Running, 0, 0, Some(1)),
            (RunStatus::Running, 1, 4, Some(2)),
            (RunStatus::Running, 2, 4, None),
            (RunStatus::Running, 2, 3, Some(1)),
            (RunStatus::Queued, 2, 4, Some(2)),
            (RunStatus::Queued, 2, 3, Some(0)),
            (RunStatus::WaitingPermission, 2, 4, Some(2)),
        ] {
            let mut run = unfinished(status);
            (run.crashes, run.crash_mark) = (before, mark);
            let found = goes_on(&run, NOW, |_| true).ok().map(|on| on.crashes);
            assert_eq!(found, now, "{status:?}, {before} crashes at step {mark}");
        }
    }

    // spec: durable-execution.R-020
    #[test]
    fn an_old_run_goes_on_only_when_it_waits_for_a_card() {
        for (status, age, expected) in [
            (RunStatus::Running, MAX_AGE_MS, true),
            (RunStatus::Running, MAX_AGE_MS + 1, false),
            (RunStatus::Queued, MAX_AGE_MS + 1, false),
            (RunStatus::WaitingPermission, 5 * MAX_AGE_MS, true),
        ] {
            let mut run = unfinished(status);
            run.last_ms = NOW - age;
            let found = goes_on(&run, NOW, |_| true).is_ok();
            assert_eq!(found, expected, "{status:?}, {age}");
        }
    }

    // spec: durable-execution.R-016
    #[test]
    fn a_cancelled_run_and_one_without_a_readable_record_end() {
        assert!(goes_on(&unfinished(RunStatus::Cancelling), NOW, |_| true).is_err());
        for record in [None, Some("{}".to_owned())] {
            let mut run = unfinished(RunStatus::Running);
            run.record = record;
            assert!(goes_on(&run, NOW, |_| true).is_err());
        }
    }

    // spec: durable-execution.R-003
    #[test]
    fn a_run_that_was_not_the_owners_does_not_become_theirs() {
        let saved = SavedRun::new(&RunToolPolicy::default(), &[], &[], None, None);
        let read = SavedRun::from_json(&saved.to_json().expect("json")).expect("read back");
        assert!(!read.policy().owner);
        assert!(read.policy().allowed_tools.is_none());
    }

    #[test]
    fn a_record_of_another_format_is_refused() {
        let mut saved = SavedRun::new(&RunToolPolicy::default(), &[], &[], None, None);
        saved.version = VERSION + 1;
        assert!(SavedRun::from_json(&saved.to_json().expect("json")).is_err());
    }
}
