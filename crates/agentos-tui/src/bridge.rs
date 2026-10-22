//! Runtime bridge: spawns agent runs, forwards events to the UI, handles
//! cancellation, model (re)builds, discovery, sessions and approvals.
//!
//! Ownership: the bridge lives on the async side; the UI holds its
//! `Sender<UiEvent>`. The bridge never touches terminal state.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use agentos::config::ProviderEntry;
use agentos::session::SessionStore;
use agentos::{Agent, AgentEvent, EventStream};
use agentos_core::permission::{ApprovalHandler, PermissionRequest};
use async_trait::async_trait;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::events::{APPROVAL_CHANNEL_CAPACITY, ApprovalAnswer, ApprovalPrompt, UiEvent};
use crate::theme::Tone;

/// Builds an agent for a model spec (None = config default / unchanged).
/// The CLI closes over its `ResolvedConfig`; the TUI supplies the spec
/// from the picker. Returns the built agent or an actionable error.
pub type MakeAgentFn = Arc<
    dyn Fn(
            Option<String>,
            Arc<dyn ApprovalHandler>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Agent, String>> + Send>>
        + Send
        + Sync,
>;

/// Everything the TUI needs from the CLI wiring.
pub struct TuiContext {
    pub workspace: std::path::PathBuf,
    pub workspace_title: String,
    pub agent_name: String,
    pub providers: BTreeMap<String, ProviderEntry>,
    pub store: Option<Arc<dyn SessionStore>>,
    pub make_agent: MakeAgentFn,
    pub initial_model: Option<String>,
    /// Theme name from agentos.jsonc `[tui].theme` (default preference).
    pub config_theme: Option<String>,
    /// Full `[tui]` config section (prefs merge beneath tui.jsonc files).
    pub config_tui: Option<agentos::config::TuiSection>,
    pub initial_session: Option<agentos::SessionId>,
    pub tool_summaries: Vec<(String, String)>,
    pub agent_identities: Vec<String>,
}

pub struct Bridge {
    ctx: TuiContext,
    ui_tx: tokio::sync::mpsc::Sender<UiEvent>,
    approval_tx: tokio::sync::mpsc::Sender<ApprovalPrompt>,
    agent: tokio::sync::Mutex<Option<Arc<Agent>>>,
    active: Arc<tokio::sync::Mutex<Option<ActiveRun>>>,
    session: tokio::sync::Mutex<Option<agentos::SessionId>>,
    approval_cache: Arc<std::sync::Mutex<HashMap<String, bool>>>,
}

/// Warms the agent build in the background so the first prompt does not
/// pay assembly + provider construction cost.
pub async fn warm_agent(bridge: &Arc<Bridge>) {
    if let Err(e) = bridge.ensure_agent(None).await {
        bridge
            .flash(Tone::Warning, format!("agent build failed: {e}"))
            .await;
    }
}

struct ActiveRun {
    token: CancellationToken,
}

impl Bridge {
    pub fn new(
        ctx: TuiContext,
        ui_tx: tokio::sync::mpsc::Sender<UiEvent>,
    ) -> (Arc<Self>, tokio::sync::mpsc::Receiver<ApprovalPrompt>) {
        let (approval_tx, approval_rx) =
            tokio::sync::mpsc::channel::<ApprovalPrompt>(APPROVAL_CHANNEL_CAPACITY);
        let bridge = Arc::new(Self {
            approval_tx,
            ctx,
            ui_tx,
            agent: tokio::sync::Mutex::new(None),
            active: Arc::new(tokio::sync::Mutex::new(None)),
            session: tokio::sync::Mutex::new(None),
            approval_cache: Arc::new(std::sync::Mutex::new(HashMap::new())),
        });
        (bridge, approval_rx)
    }

    pub fn workspace(&self) -> &std::path::Path {
        &self.ctx.workspace
    }

    pub fn agent_name(&self) -> &str {
        &self.ctx.agent_name
    }

    pub fn initial_model(&self) -> Option<String> {
        self.ctx.initial_model.clone()
    }

    /// Establishes the session the run should continue with (startup
    /// `--session` flag).
    pub async fn set_initial_session(&self) {
        if let Some(session) = self.ctx.initial_session {
            *self.session.lock().await = Some(session);
        }
    }

    pub async fn current_session(&self) -> Option<agentos::SessionId> {
        *self.session.lock().await
    }

    /// Sends a status flash (used from background tasks).
    pub async fn flash(&self, tone: Tone, text: impl Into<String>) {
        let _ = self
            .ui_tx
            .send(UiEvent::Flash {
                tone,
                text: text.into(),
            })
            .await;
    }

    pub fn providers(&self) -> &BTreeMap<String, ProviderEntry> {
        &self.ctx.providers
    }

    pub fn tool_summaries(&self) -> &[(String, String)] {
        &self.ctx.tool_summaries
    }

    pub fn agent_identities(&self) -> &[String] {
        &self.ctx.agent_identities
    }

    pub fn store(&self) -> Option<Arc<dyn SessionStore>> {
        self.ctx.store.clone()
    }

    /// Builds (or rebuilds) the agent for `spec`; updates internal state
    /// only on success. `spec` is the canonical `provider/model` string —
    /// rebuilt agents receive exactly this string, so prefixes are never
    /// duplicated.
    pub async fn ensure_agent(&self, spec: Option<String>) -> Result<Arc<Agent>, String> {
        let mut guard = self.agent.lock().await;
        if let (None, Some(existing)) = (spec.as_ref(), guard.as_ref()) {
            return Ok(existing.clone());
        }
        let handler: Arc<dyn ApprovalHandler> = Arc::new(BridgeApproval {
            tx: self.approval_tx.clone(),
            cache: self.approval_cache.clone(),
            next_id: std::sync::atomic::AtomicU64::new(1),
        });
        let make = self.ctx.make_agent.clone();
        let built = make(spec.clone(), handler).await?;
        let agent = Arc::new(built);
        *guard = Some(agent.clone());
        Ok(agent)
    }

    /// Submits a prompt: creates/continues the durable session and
    /// spawns the streaming run.
    pub async fn submit_prompt(&self, prompt: &str) -> Result<(), String> {
        if self.active.lock().await.is_some() {
            return Err("a run is already active; Ctrl+C cancels it".to_owned());
        }
        let agent = self
            .ensure_agent(None)
            .await
            .map_err(|e| format!("model unavailable: {e}"))?;

        // Session continuity: first prompt creates, later prompts resume.
        let mut session_guard = self.session.lock().await;
        let session = match *session_guard {
            Some(existing) => Some(existing),
            None => match &self.ctx.store {
                Some(store) => {
                    let title: String = prompt.trim_start().chars().take(80).collect();
                    let created = store
                        .create_session(&title)
                        .await
                        .map_err(|e| format!("session create failed: {e}"))?;
                    *session_guard = Some(created);
                    Some(created)
                }
                None => None,
            },
        };
        drop(session_guard);

        let token = CancellationToken::new();
        let stream = match session {
            Some(id) => agent
                .stream_resuming(id, prompt)
                .await
                .map_err(|e| format!("run failed to start: {e}"))?,
            None => agent
                .stream(prompt)
                .await
                .map_err(|e| format!("run failed to start: {e}"))?,
        };

        let run_token = token.clone();
        let ui_tx = self.ui_tx.clone();
        let active_slot = self.active.clone();
        tokio::spawn(async move {
            forward_run(stream, ui_tx, run_token).await;
            // The forward task is the single owner of run completion:
            // clear the active slot when it ends.
            *active_slot.lock().await = None;
        });

        *self.active.lock().await = Some(ActiveRun {
            token: token.clone(),
        });
        if let Some(id) = session {
            let _ = self
                .ui_tx
                .send(UiEvent::SessionActivated(id.to_string()))
                .await;
            let _ = self
                .ui_tx
                .send(UiEvent::Flash {
                    tone: Tone::Info,
                    text: format!("session {}", short_id(&id.to_string())),
                })
                .await;
        }
        Ok(())
    }

    /// Cancels the active run (Ctrl+C). Returns true if one was active.
    pub async fn cancel_active(&self) -> bool {
        match self.active.lock().await.take() {
            Some(run) => {
                run.token.cancel();
                true
            }
            None => false,
        }
    }

    pub async fn run_active(&self) -> bool {
        self.active.lock().await.is_some()
    }

    pub async fn set_session(&self, session: agentos::SessionId) {
        *self.session.lock().await = Some(session);
    }

    pub async fn reset_session(&self) {
        *self.session.lock().await = None;
    }

    /// Selects a model through the canonical spec path.
    pub async fn select_model(&self, spec: String) -> Result<String, String> {
        let cleaned = normalize_model_spec(&spec)?;
        let agent = self.ensure_agent(Some(cleaned.clone())).await?;
        let model = agent.model().to_owned();
        Ok(model)
    }

    /// Refreshes the model catalog from every configured provider
    /// instance, streaming per-provider results to the UI.
    pub async fn refresh_catalog(&self) {
        for (name, entry) in self.ctx.providers.clone() {
            let ui_tx = self.ui_tx.clone();
            tokio::spawn(async move {
                let result = match agentos::config::construct_provider(&name, &entry) {
                    Ok(provider) => match provider.list_models().await {
                        Ok(models) => Ok(models),
                        Err(e) => Err(e.to_string()),
                    },
                    Err(e) => Err(e.to_string()),
                };
                let _ = ui_tx
                    .send(UiEvent::ModelCatalog {
                        provider: name,
                        models: result,
                        done: true,
                    })
                    .await;
            });
        }
    }

    /// Lists sessions (bounded to most recent 50).
    pub async fn list_sessions(&self) {
        let Some(store) = self.ctx.store.clone() else {
            let _ = self.ui_tx.send(UiEvent::Sessions(vec![])).await;
            return;
        };
        let ui_tx = self.ui_tx.clone();
        tokio::spawn(async move {
            let sessions = store.list_sessions().await.unwrap_or_default();
            let _ = ui_tx.send(UiEvent::Sessions(sessions)).await;
        });
    }

    /// Fetches the current git branch (best-effort, once per call).
    pub fn refresh_git_branch(&self) {
        let ui_tx = self.ui_tx.clone();
        let workspace = self.ctx.workspace.clone();
        tokio::spawn(async move {
            let branch = tokio::task::spawn_blocking(move || {
                std::process::Command::new("git")
                    .args(["rev-parse", "--abbrev-ref", "HEAD"])
                    .current_dir(&workspace)
                    .output()
                    .ok()
                    .filter(|out| out.status.success())
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .await
            .ok()
            .flatten();
            let _ = ui_tx.send(UiEvent::GitBranch(branch)).await;
        });
    }

    /// Scans the workspace for `@` mention candidates (bounded, shallow).
    pub fn refresh_file_mentions(&self) {
        let ui_tx = self.ui_tx.clone();
        let workspace = self.ctx.workspace.clone();
        tokio::spawn(async move {
            let files = tokio::task::spawn_blocking(move || {
                let mut files = Vec::new();
                collect_source_files(&workspace, 0, 3, 400, &mut files);
                files.sort();
                files
            })
            .await
            .unwrap_or_default();
            let _ = ui_tx.send(UiEvent::FileMentions(files)).await;
        });
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Normalizes a model spec: trims, forbids empty/odd shapes, collapses
/// duplicated provider prefixes (`opencode/opencode/x` -> `opencode/x`).
pub fn normalize_model_spec(spec: &str) -> Result<String, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("model spec is empty; expected provider/model".to_owned());
    }
    let parts: Vec<&str> = spec.split('/').filter(|p| !p.is_empty()).collect();
    let deduped = if parts.len() >= 3 && parts[0] == parts[1] {
        // duplicated instance prefix (`a/a/model-id` -> `a/model-id`)
        format!("{}/{}", parts[0], parts[2..].join("/"))
    } else {
        parts.join("/")
    };
    let count = deduped.split('/').count();
    match count {
        1 | 2 => Ok(deduped),
        n => Err(format!(
            "model spec {deduped:?} has {n} path segments; expected `provider/model`"
        )),
    }
}

/// Forwards a run's events into the UI channel with coalescing of
/// high-frequency text deltas.
async fn forward_run(
    mut stream: EventStream,
    ui_tx: tokio::sync::mpsc::Sender<UiEvent>,
    token: CancellationToken,
) {
    let mut pending_delta = String::new();
    loop {
        let next = tokio::select! {
            event = stream.next() => event,
            _ = token.cancelled() => {
                // The runtime also cancels via token; keep draining until
                // the stream ends so terminal events still arrive.
                stream.next().await
            }
        };
        match next {
            Some(AgentEvent::ModelResponseChunk { text }) => {
                pending_delta.push_str(&text);
                if pending_delta.len() >= 256 {
                    let _ = ui_tx
                        .send(UiEvent::Runtime(Box::new(AgentEvent::ModelResponseChunk {
                            text: std::mem::take(&mut pending_delta),
                        })))
                        .await;
                }
            }
            Some(other) => {
                if !pending_delta.is_empty() {
                    let _ = ui_tx
                        .send(UiEvent::Runtime(Box::new(AgentEvent::ModelResponseChunk {
                            text: std::mem::take(&mut pending_delta),
                        })))
                        .await;
                }
                let _ = ui_tx.send(UiEvent::Runtime(Box::new(other))).await;
            }
            None => break,
        }
    }
    if !pending_delta.is_empty() {
        let _ = ui_tx
            .send(UiEvent::Runtime(Box::new(AgentEvent::ModelResponseChunk {
                text: pending_delta,
            })))
            .await;
    }
    // Surface the run outcome: a run may fail before it emits any
    // lifecycle event; `result()` is the single source of truth for
    // terminal outcomes.
    match stream.result().await {
        Ok(_) => {}
        Err(error) => {
            let _ = ui_tx
                .send(UiEvent::Runtime(Box::new(AgentEvent::RunFailed {
                    run_id: agentos::RunId::new(),
                    error: error.to_string(),
                })))
                .await;
        }
    }
    let _ = ui_tx.send(UiEvent::RunTaskEnded).await;
}

/// Walks the workspace shallowly collecting relative file paths for
/// `@`-mention completion. Bounded depth + count.
fn collect_source_files(
    root: &std::path::Path,
    depth: usize,
    max_depth: usize,
    max_files: usize,
    out: &mut Vec<String>,
) {
    if depth > max_depth || out.len() >= max_files {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_source_files(&path, depth + 1, max_depth, max_files, out);
        } else {
            if let Ok(rel) = path.strip_prefix(root).map(|p| p.to_path_buf()) {
                out.push(rel.to_string_lossy().to_string());
            }
            if out.len() >= max_files {
                return;
            }
        }
    }
}

/// The bridge's approval handler: routes `Ask` decisions to the UI and
/// implements session-scoped approval caching.
struct BridgeApproval {
    tx: tokio::sync::mpsc::Sender<ApprovalPrompt>,
    cache: Arc<std::sync::Mutex<HashMap<String, bool>>>,
    next_id: std::sync::atomic::AtomicU64,
}

impl BridgeApproval {
    fn cache_key(request: &PermissionRequest) -> String {
        format!(
            "{}:{}",
            request.tool,
            serde_json::to_string(&request.input).unwrap_or_default()
        )
    }
}

#[async_trait]
impl ApprovalHandler for BridgeApproval {
    async fn request_approval(&self, request: &PermissionRequest) -> bool {
        let key = Self::cache_key(request);
        if let Some(cached) = self.cache.lock().expect("cache lock").get(&key) {
            return *cached;
        }
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<ApprovalAnswer>();
        let prompt = ApprovalPrompt {
            id,
            request: request.clone(),
            reply: reply_tx,
        };
        if self.tx.send(prompt).await.is_err() {
            return false; // UI gone; deny
        }
        // A missing UI (dialog dropped) denies by contract.
        match tokio::time::timeout(Duration::from_secs(3600), reply_rx).await {
            Ok(Ok(ApprovalAnswer::AllowOnce)) => true,
            Ok(Ok(answer @ (ApprovalAnswer::AllowSession | ApprovalAnswer::Deny))) => {
                let approved = answer == ApprovalAnswer::AllowSession;
                self.cache.lock().expect("cache lock").insert(key, approved);
                approved
            }
            _ => false,
        }
    }
}
