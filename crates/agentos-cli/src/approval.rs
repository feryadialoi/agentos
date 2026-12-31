//! Approval in the terminal, with and without auto mode.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use agentos::auto_mode::{AutoRun, CardAnswer, CardNote};
use agentos::wraps::Wraps;
use agentos_core::permission::{ApprovalHandler, ApprovalOutcome, PermissionRequest};
use agentos_server::broker::shell_grant_names;
use agentos_tools::auto_rules::{self, Verdict};
use agentos_tools::command_risk;
use agentos_tools::web_fetch::{self, WEB_FETCH};
use async_trait::async_trait;

use crate::allowed::words;

/// What an "always allow" on a call covers.
pub struct Grant {
    pub keys: Vec<String>,
    /// For the person, such as "`cargo test`" or "file edits".
    pub covers: String,
    /// It covers this one command or file, because more would be too much.
    /// Auto-approve does not take such a call by itself.
    pub exact: bool,
}

/// In the `_meta` of an "always allow" that has [`Grant::exact`].
pub const EXACT: &str = "agentos.dev/exact";

/// The key of all ordinary file edits.
pub const EDITS: &str = "edits";

/// A tool for the person: `gateos.notion__create_page` reached through a
/// gateway is `notion: create_page (gateos)`.
pub fn shown_tool(tool: &str) -> String {
    match tool
        .split_once('.')
        .and_then(|(server, rest)| Some((server, rest.split_once("__")?)))
    {
        Some((_, (service, name))) if service.is_empty() || name.is_empty() => tool.to_owned(),
        // One of the gateway itself.
        Some((server, (service, name))) if service == server => format!("{server}: {name}"),
        Some((server, (service, name))) => format!("{service}: {name} ({server})"),
        _ => tool.to_owned(),
    }
}

/// `None` when only a person can allow the call, each time. `request` is
/// one that `wraps` has opened.
pub fn grant_of(
    request: &PermissionRequest,
    folder: &std::path::Path,
    wraps: &Wraps,
) -> Option<Grant> {
    let (tool, input) = (&*request.tool, &request.input);
    if request.after_interruption || wraps.asks_each_time(tool, input) {
        return None;
    }
    // The same keys as a call of one of them has: allowed is allowed.
    if let Some(Some(tools)) = wraps.several(tool, input) {
        let nothing = serde_json::Value::Null;
        let always_asks =
            |tool: &String| matches!(auto_rules::judge(tool, &nothing, folder), Verdict::Ask(_));
        return (!tools.iter().any(always_asks)).then(|| Grant {
            keys: tools.iter().map(|tool| format!("tool:{tool}")).collect(),
            covers: listed(tools.iter().map(|tool| shown_tool(tool))),
            exact: false,
        });
    }
    let one = |key: String, exact| Grant {
        covers: words(&key),
        keys: vec![key],
        exact,
    };
    let verdict = auto_rules::judge(tool, input, folder);
    if matches!(verdict, Verdict::Ask(_)) {
        return None;
    }
    let text = |key: &str| input[key].as_str().map(str::to_owned);
    let file = match tool {
        "shell" => auto_rules::written_file(input),
        "write_file" | "edit_file" => text("path"),
        _ => None,
    };
    if let Some(path) = file {
        return Some(match auto_rules::judge_file(&path, folder) {
            Verdict::Safe(_) => one(EDITS.into(), false),
            _ => one(format!("file:{path}"), true),
        });
    }
    if tool == "shell" {
        let names = shell_grant_names(tool, input);
        let first = matches!(verdict, Verdict::AskFirst(_));
        let too_much = names.iter().any(|name| auto_rules::runs_any_code(name));
        if !names.is_empty() && !first && !too_much {
            return Some(Grant {
                keys: names.iter().map(|name| format!("shell:{name}")).collect(),
                covers: listed(names.iter().map(|name| format!("`{name}`"))),
                exact: false,
            });
        }
        let command = text("command").or_else(|| text("cmd"))?;
        let key = match text("cwd").filter(|cwd| cwd != ".") {
            Some(cwd) => format!("exactly:{command} (in {cwd})"),
            None => format!("exactly:{command}"),
        };
        return Some(Grant {
            covers: "exactly this command".into(),
            // Auto-approve runs a script as it always did.
            ..one(key, first || names.is_empty())
        });
    }
    if tool == WEB_FETCH {
        return web_fetch::site_of(input).map(|site| one(format!("web:{site}"), false));
    }
    Some(one(format!("tool:{tool}"), false))
}

fn listed(names: impl Iterator<Item = String>) -> String {
    names.collect::<Vec<_>>().join(", ")
}

/// What a person should know before they answer: why the call is risky, that
/// it may have run already, and why auto mode asks.
pub fn warnings(request: &PermissionRequest, note: Option<&CardNote>) -> Vec<String> {
    let risks = command_risk::assess_tool_call(&request.tool, &request.input)
        .filter(command_risk::Risk::is_risky)
        .map(|risk| format!("Careful: {}.", risk.matches.join(", ")));
    let again = request
        .after_interruption
        .then(|| "This call may have run already, before it was interrupted.".to_owned());
    let why = note.map(|note| format!("Why it asks: {}", note.reason));
    [risks, again, why].into_iter().flatten().collect()
}

/// The note on the card of a call about which a hook wants the person to
/// decide. An "always allow" would not count: the hook asks again.
pub fn note_of_hook(why: &str) -> CardNote {
    CardNote {
        reason: format!("a hook asks: {why}"),
        once_only: true,
    }
}

/// The answer of a card; `None` when nobody answered.
pub fn card_answer(owner: Option<bool>) -> CardAnswer {
    CardAnswer {
        outcome: match owner {
            Some(true) => ApprovalOutcome::Approved,
            Some(false) => ApprovalOutcome::Denied,
            None => ApprovalOutcome::NoAnswer,
        },
        owner,
    }
}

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

    async fn request_from_person(&self, request: &PermissionRequest, why: &str) -> ApprovalOutcome {
        let reason = note_of_hook(why).reason;
        card_answer(self.ask(request, Some(&reason)).await).outcome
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
        card_answer(owner)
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

    async fn request_from_person(&self, request: &PermissionRequest, why: &str) -> ApprovalOutcome {
        InteractiveApproval.request_from_person(request, why).await
    }
}
