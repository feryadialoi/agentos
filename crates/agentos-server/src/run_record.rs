//! What the server saves of a run so that it can go on after a restart
//! (ADR 0055): how the run was started, and every tool call as it starts and
//! ends. Both are deleted in the transaction that ends the run.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use agentos::RunToolPolicy;
use agentos_core::ids::ToolCallId;
use agentos_core::message::ContentBlock;
use agentos_core::run_journal::RunJournal;
use agentos_core::tool::ToolCaller;

use crate::budgets::UsageAccount;
use crate::persist::ExecutionStore;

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
}

impl SavedRun {
    pub fn new(
        policy: &RunToolPolicy,
        images: &[ContentBlock],
        required_files: &[PathBuf],
        usage_account: Option<&UsageAccount>,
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
        let saved = SavedRun::new(&policy, &images, &["out.html".into()], Some(&account));

        let read = SavedRun::from_json(&saved.to_json().expect("json")).expect("read back");

        assert_eq!(read, saved);
        assert_eq!(read.images, images);
        assert_eq!(read.usage_account, Some(account));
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

    // spec: durable-execution.R-003
    #[test]
    fn a_run_that_was_not_the_owners_does_not_become_theirs() {
        let saved = SavedRun::new(&RunToolPolicy::default(), &[], &[], None);
        let read = SavedRun::from_json(&saved.to_json().expect("json")).expect("read back");
        assert!(!read.policy().owner);
        assert!(read.policy().allowed_tools.is_none());
    }

    #[test]
    fn a_record_of_another_format_is_refused() {
        let mut saved = SavedRun::new(&RunToolPolicy::default(), &[], &[], None);
        saved.version = VERSION + 1;
        assert!(SavedRun::from_json(&saved.to_json().expect("json")).is_err());
    }
}
