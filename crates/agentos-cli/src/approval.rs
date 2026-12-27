//! Approval in the terminal, with and without auto mode.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use agentos::auto_mode::{AutoRun, CardAnswer, CardNote};
use agentos_core::permission::{ApprovalHandler, ApprovalOutcome, PermissionRequest};
use async_trait::async_trait;

/// Prompts the human operator for approval on `ask` decisions.
#[derive(Default)]
pub struct InteractiveApproval;

impl InteractiveApproval {
    /// The person's answer; `None` when nobody can type one.
    async fn ask(&self, request: &PermissionRequest, why: Option<&str>) -> Option<bool> {
        let input = serde_json::to_string(&request.input).unwrap_or_else(|_| "{}".into());
        // By characters: a cut inside one panics.
        let shown = match input.char_indices().nth(300) {
            Some((end, _)) => format!("{}…", &input[..end]),
            None => input,
        };
        let why = why.map_or(String::new(), |why| format!("  why it asks: {why}\n"));
        let prompt = format!(
            "[approve] {} ({})\n  args: {shown}\n{why}approve? [y/N] ",
            request.tool,
            match request.side_effect {
                agentos_core::tool::SideEffect::ReadOnly => "read-only",
                agentos_core::tool::SideEffect::MutatesWorkspace => "mutates workspace",
                agentos_core::tool::SideEffect::ExternalProcess => "external process",
                agentos_core::tool::SideEffect::Network => "network",
            },
        );

        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            {
                let mut out = std::io::stdout();
                let _ = write!(out, "\n{prompt}");
                let _ = out.flush();
            }
            let mut line = String::new();
            match std::io::stdin().read_line(&mut line) {
                // The end of the input: there is no person.
                Ok(0) | Err(_) => None,
                Ok(_) => Some(matches!(
                    line.trim().to_ascii_lowercase().as_str(),
                    "y" | "yes"
                )),
            }
        })
        .await
        .ok()
        .flatten()
    }
}

#[async_trait]
impl ApprovalHandler for InteractiveApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        self.ask(request, None).await == Some(true)
    }
}

/// Auto mode in front of the terminal prompt.
pub struct AutoApproval {
    run: Arc<AutoRun>,
    /// Calls approved in this run that need no second answer, with
    /// `--remember`.
    remembered: Option<Mutex<HashSet<String>>>,
}

impl AutoApproval {
    pub fn new(run: Arc<AutoRun>, remember: bool) -> Self {
        Self {
            run,
            remembered: remember.then(Mutex::default),
        }
    }

    async fn card(&self, request: &PermissionRequest, note: Option<CardNote>) -> CardAnswer {
        let why = note.as_ref().map(|note| note.reason.as_str());
        let owner = InteractiveApproval.ask(request, why).await;
        if let (Some(true), Some(remembered)) = (owner, &self.remembered) {
            let mut remembered = remembered.lock().expect("remembered approvals");
            remembered.insert(key(request));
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

fn key(request: &PermissionRequest) -> String {
    format!("{}|{}", request.tool, request.input)
}

#[async_trait]
impl ApprovalHandler for AutoApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        self.request_approval_outcome(request).await == ApprovalOutcome::Approved
    }

    async fn request_approval_outcome(&self, request: &PermissionRequest) -> ApprovalOutcome {
        let granted = self.remembered.as_ref().is_some_and(|remembered| {
            let remembered = remembered.lock().expect("remembered approvals");
            remembered.contains(&key(request))
        });
        self.run
            .resolve(request, granted, |note| self.card(request, note))
            .await
    }
}
