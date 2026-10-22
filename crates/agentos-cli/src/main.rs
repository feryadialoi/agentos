//! The `agentos` command-line coding agent.

mod approval;
mod config_resolve;

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use futures::StreamExt;
use uuid::Uuid;

use agentos::policies::{Decision, MapPolicy, SideEffectPolicy};
use agentos::prelude::*;
use agentos::session::SessionStore;
use agentos::{Agent, SessionId};

use crate::approval::InteractiveApproval;
use crate::config_resolve::ResolvedConfig;

/// Inspect this repository, invoke tools, and produce a grounded answer.
#[derive(Parser)]
#[command(
    name = "agentos",
    version,
    about = "Rust-native coding agent",
    after_help = "Run `agentos` alone for the interactive terminal UI."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Session to continue (TUI mode).
    #[arg(long, global = true)]
    session: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Interactive terminal UI (default when run without a subcommand).
    Tui {
        #[command(subcommand)]
        command: Option<TuiCommand>,
    },
    /// Run a single prompt through the agent.
    Run {
        prompt: String,
        /// Model as `provider/model` or a bare model id.
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Auto-approve `ask` decisions (trusted development only).
        #[arg(long)]
        auto_approve: bool,
        /// Remember approved tool calls for the rest of the session.
        #[arg(long)]
        remember: bool,
        /// Continue this session.
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        max_turns: Option<u32>,
    },
    /// List registered tools.
    Tools,
    /// Model and provider inspection.
    Models {
        #[command(subcommand)]
        command: ModelsCommand,
    },
    /// Provider instance management and testing.
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
    /// Show the resolved configuration.
    Config,
    /// Session management.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Connect to configured MCP servers and list their tools.
    Mcp,
    /// List registered subagent identities from the [agents] config.
    AgentsList,
    /// Serve the HTTP control API.
    Serve {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        /// Bearer token for API access (falls back to AGENTOS_API_KEY /
        /// config `[server].api_key`).
        #[arg(long)]
        api_key: Option<String>,
    },
    /// Check that the environment is ready.
    Doctor,
}

#[derive(Subcommand)]
enum TuiCommand {
    /// Launch the interactive terminal UI.
    Start {
        /// Session to continue.
        #[arg(long)]
        session: Option<String>,
    },
    /// Fall back to the classic text REPL.
    Repl {
        /// Session to continue.
        #[arg(long)]
        session: Option<String>,
    },
}

#[derive(Subcommand)]
enum SessionCommand {
    /// List stored sessions.
    List,
    /// Show a session's message history.
    Show { id: String },
}

#[derive(Subcommand)]
enum ModelsCommand {
    /// List configured provider instances and, where the endpoint
    /// supports discovery, their model ids.
    List {
        /// Restrict to one configured provider instance.
        #[arg(long)]
        provider: Option<String>,
    },
}

#[derive(Subcommand)]
enum ProviderCommand {
    /// List configured provider instances (from agentos.jsonc).
    List,
    /// Create agentos.jsonc with one provider entry (does not edit
    /// existing files; edit those to add instances and keep comments).
    Add {
        /// Instance name used in `<instance>/<model>` specs.
        name: String,
        /// Provider type: openai | anthropic | openai-compatible.
        #[arg(long)]
        r#type: String,
        /// Endpoint root (must include the version path, e.g. …/v1).
        #[arg(long)]
        base_url: Option<String>,
        /// Env var holding the credential.
        #[arg(long)]
        api_key_env: Option<String>,
        /// Default model spec recorded in the file.
        #[arg(long)]
        model: Option<String>,
    },
    /// Verifies a configured provider with one real inference request.
    Test {
        /// Configured provider instance name.
        name: String,
        /// Model id to probe; defaults to a cheap, provider-known id.
        #[arg(long)]
        model: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Some(Command::Run {
            prompt,
            model,
            workspace,
            auto_approve,
            remember,
            session,
            max_turns,
        }) => {
            let resolved =
                ResolvedConfig::resolve(workspace, model, max_turns, auto_approve, remember)
                    .map_err(|e| anyhow::anyhow!(e))?;
            let store = open_session_store(&resolved).await;
            let session_id = match session.as_deref() {
                Some(text) => Some(parse_session_id(text)?),
                None => None,
            };
            let agent = build_agent(&resolved, store.clone()).await?;
            match (session_id, store) {
                (Some(session_id), Some(_)) => {
                    run_session_checked(&agent, session_id, &prompt).await
                }
                (Some(_), None) => Err(anyhow::anyhow!(
                    "sessions are disabled; cannot continue a session"
                )),
                (None, _) => run_streaming(&agent, &prompt).await,
            }
        }
        Some(Command::Tui { command }) => {
            let repl_fallback = match &command {
                Some(TuiCommand::Start { session }) => (session.clone(), false),
                Some(TuiCommand::Repl { session }) => (session.clone(), true),
                None => (None, false),
            };
            let (session, repl_flag) = repl_fallback;
            let session_id = match session.as_deref() {
                Some(text) => Some(parse_session_id(text)?),
                None => None,
            };
            if repl_flag {
                repl(session_id).await
            } else {
                launch_tui(session_id).await
            }
        }
        Some(Command::Tools) => {
            let resolved = ResolvedConfig::resolve(None, None, None, false, false)
                .map_err(|e| anyhow::anyhow!(e))?;
            println!(
                "Default tools registered for workspace {}:",
                resolved.workspace.display()
            );
            for (name, description) in default_tool_summaries() {
                println!("  {:<12} {}", name, description);
            }
            Ok(())
        }
        Some(Command::Models { command }) => match command {
            ModelsCommand::List { provider } => models_list(provider).await,
        },
        Some(Command::Provider { command }) => match command {
            ProviderCommand::List => provider_list().await,
            ProviderCommand::Add {
                name,
                r#type,
                base_url,
                api_key_env,
                model,
            } => provider_add(name, r#type, base_url, api_key_env, model).await,
            ProviderCommand::Test { name, model } => provider_test(name, model).await,
        },
        Some(Command::Config) => {
            let resolved = ResolvedConfig::resolve(None, None, None, false, false)
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("agent-name:      {}", resolved.agent_name);
            println!(
                "model:           {}",
                resolved
                    .model
                    .as_deref()
                    .unwrap_or("(unset; set `model` in agentos.jsonc or --model)")
            );
            println!(
                "provider-instances: {}",
                if resolved.providers.is_empty() {
                    "(none)".to_owned()
                } else {
                    resolved
                        .providers
                        .iter()
                        .map(|(n, e)| format!("{n}={e:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            );
            println!("workspace:       {}", resolved.workspace.display());
            println!("max-turns:       {}", resolved.max_turns);
            println!(
                "permissions:     default={:?}, overrides={:?}",
                resolved.permission_default, resolved.tool_permissions
            );
            println!("remember:        {}", resolved.remember_approvals);
            println!(
                "sessions:        {} at {}",
                resolved.sessions_enabled,
                resolved.session_db.display()
            );
            Ok(())
        }
        Some(Command::Session { command }) => session_command(command).await,
        Some(Command::Mcp) => mcp_list().await,
        Some(Command::AgentsList) => agents_list().await,
        Some(Command::Serve {
            host,
            port,
            api_key,
        }) => serve(host, port, api_key).await,
        Some(Command::Doctor) => doctor().await,
        None if cli.session.is_some() => {
            // `agentos --session <id>` continues a session in the new TUI.
            let session_id = parse_session_id(cli.session.as_deref().expect("checked"))?;
            launch_tui(Some(session_id)).await
        }
        None => launch_tui(None).await,
    }
}

fn parse_session_id(text: &str) -> Result<SessionId> {
    let uuid = Uuid::from_str(text.trim())
        .map_err(|e| anyhow::anyhow!("invalid session id {text:?}: {e}"))?;
    Ok(SessionId::from_uuid(uuid))
}

/// Assembles the TUI context from resolved configuration and launches
/// the interactive terminal UI. Sessions are optional: the picker and
/// resume features degrade gracefully when persistence is disabled.
async fn launch_tui(session: Option<SessionId>) -> Result<()> {
    let resolved =
        ResolvedConfig::resolve(None, None, None, false, false).map_err(|e| anyhow::anyhow!(e))?;
    let store = open_session_store(&resolved).await;

    let make_agent: agentos_tui::MakeAgentFn = {
        let resolved = resolved.clone();
        let store = store.clone();
        Arc::new(move |spec, approvals| {
            let mut resolved = resolved.clone();
            if let Some(spec) = spec {
                resolved.model = Some(spec);
            }
            let store = store.clone();
            Box::pin(async move {
                let builder = crate::build_agent_builder(&resolved, store, Some(approvals))
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                builder.build().map_err(|e| format!("{e:#}"))
            })
        })
    };

    let workspace_title = resolved
        .workspace
        .canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| resolved.workspace.display().to_string());

    let agent_identities = resolved
        .agents
        .as_ref()
        .map(|agents| agents.specs.keys().cloned().collect())
        .unwrap_or_default();

    let mut summaries: Vec<(String, String)> = default_tool_summaries()
        .into_iter()
        .map(|(name, description)| (name.to_owned(), description.to_owned()))
        .collect();
    for server in resolved.mcp_servers.keys() {
        summaries.push((format!("mcp[{server}]"), "MCP server tools".to_owned()));
    }

    let config = agentos::Config::load(&resolved.workspace).unwrap_or_default();
    let ctx = agentos_tui::TuiContext {
        workspace: resolved.workspace.clone(),
        workspace_title,
        agent_name: resolved.agent_name.clone(),
        providers: resolved.providers.clone(),
        store,
        make_agent,
        initial_model: resolved.model.clone(),
        config_theme: config.tui.as_ref().and_then(|t| t.theme.clone()),
        config_tui: config.tui.clone(),
        initial_session: session,
        tool_summaries: summaries,
        agent_identities,
    };
    let shutdown = tokio_util::sync::CancellationToken::new();
    let fallback = agentos_tui::run(ctx, shutdown).await.map_err(|e| {
        anyhow::anyhow!(
            "{e:#}; the interactive UI needs a real terminal — \
                 use `agentos run \"<prompt>\"` for one-shot invocations or \
                 `agentos tui repl` for the classic row-based REPL"
        )
    })?;
    if fallback {
        return repl(session).await;
    }
    Ok(())
}

/// Opens the durable session store if enabled; a failure degrades to no
/// persistence (logged) rather than blocking work.
async fn open_session_store(resolved: &ResolvedConfig) -> Option<Arc<dyn SessionStore>> {
    if !resolved.sessions_enabled {
        return None;
    }
    if let Some(parent) = resolved.session_db.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!("sessions disabled: cannot create {}: {e}", parent.display());
            return None;
        }
    }
    match agentos::session::sqlite::SqliteSessionStore::open(&resolved.session_db).await {
        Ok(store) => Some(Arc::new(store)),
        Err(e) => {
            tracing::warn!("sessions disabled: {e}");
            None
        }
    }
}

/// Builds an agent, or reports why it cannot be built. Interactive flows
/// use the `None` case to defer model selection to a `/model` command
/// instead of exiting.
async fn try_build_agent(
    resolved: &ResolvedConfig,
    store: Option<Arc<dyn SessionStore>>,
) -> Result<Option<Agent>> {
    let builder = build_agent_builder(resolved, store, None).await?;
    let agent = match builder.build() {
        Ok(agent) => Some(agent),
        Err(agentos::builder::BuildError::AmbiguousModel(_)) if resolved.model.is_none() => None,
        Err(e) => return Err(e).context("building agent"),
    };
    Ok(agent)
}

async fn build_agent(
    resolved: &ResolvedConfig,
    store: Option<Arc<dyn SessionStore>>,
) -> Result<Agent> {
    match try_build_agent(resolved, store).await? {
        Some(agent) => Ok(agent),
        None => Err(model_selection_hint(resolved).await),
    }
}

/// The error for one-shot flows when no model is selected: concrete,
/// copy-pasteable model ids instead of a generic pointer.
async fn model_selection_hint(resolved: &ResolvedConfig) -> anyhow::Error {
    if resolved.providers.len() != 1 {
        let names = resolved
            .providers
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let guidance = if names.is_empty() {
            "no provider instances are configured; run `agentos provider add` or edit agentos.jsonc"
                .to_owned()
        } else {
            format!(
                "no model is configured; set `\"model\": \"<provider>/<id>\"` in agentos.jsonc \
                 or pass --model. configured providers: {names}"
            )
        };
        return anyhow::anyhow!("{guidance}; run `agentos models list` for model ids");
    }
    let (instance, entry) = resolved.providers.iter().next().expect("single provider");
    let mut hint = format!(
        "no model is configured; provider instance {instance:?} is set up in agentos.jsonc."
    );
    let fallback = format!(
        " run `agentos models list --provider {instance}` to discover model ids, \
         or set one as \"model\": \"{instance}/<id>\"."
    );
    match agentos::config::construct_provider(instance, entry) {
        Ok(provider) => match provider.list_models().await {
            Ok(models) if !models.is_empty() => {
                hint.push_str(&format!(
                    " available models — set one as \"model\": \"{instance}/<id>\" in agentos.jsonc \
                     or pass --model:"
                ));
                for model in &models {
                    hint.push_str(&format!("\n  {instance}/{model}"));
                }
            }
            _ => hint.push_str(&fallback),
        },
        Err(e) => hint.push_str(&format!(" the provider instance is misconfigured: {e}")),
    }
    anyhow::anyhow!(hint)
}

/// Assembles the agent builder from resolved configuration (open-ended so
/// `serve` can compose on top with a mock fallback).
async fn build_agent_builder(
    resolved: &ResolvedConfig,
    store: Option<Arc<dyn SessionStore>>,
    approvals: Option<Arc<dyn ApprovalHandler>>,
) -> Result<AgentBuilder> {
    let mut builder = Agent::builder().name(&resolved.agent_name);
    let mut mcp_clients: Vec<Arc<agentos_mcp::client::Client>> = Vec::new();

    // Provider instances from configuration: registered under their
    // config names; resolution and family fallbacks are provider-neutral
    // (see crates/agentos/src/builder.rs). When no model is configured,
    // `build()` itself fails with an actionable selection error instead
    // of silently picking a default provider.
    for (instance, entry) in &resolved.providers {
        let provider = agentos::config::construct_provider(instance, entry)
            .with_context(|| format!("provider instance {instance}"))?;
        builder = builder.with_named_provider(instance, provider);
    }
    if let Some(model) = resolved.model.clone() {
        builder = builder.model(model);
    }
    builder = builder.workspace(&resolved.workspace);
    builder = builder.with_default_tools().max_turns(resolved.max_turns);

    // Policy assembly: default-class base + per-tool overrides.
    let mut overrides: HashMap<String, Decision> = resolved.tool_permissions.clone();
    let base: Arc<dyn PermissionPolicy> = match resolved.permission_default {
        Decision::Allow => Arc::new(agentos::policies::AllowAll),
        Decision::Deny => Arc::new(agentos::policies::DenyAll),
        Decision::Ask => Arc::new(SideEffectPolicy),
    };
    // The default decision also applies per-tool unless overridden.
    for tool in default_tool_names() {
        overrides
            .entry(tool.to_owned())
            .or_insert(resolved.permission_default);
    }
    builder = builder.with_policy(Arc::new(MapPolicy::new(overrides, base)));

    // Compaction from config.
    if let Some(name) = resolved.compaction.as_deref() {
        match agentos::builder::CompactionChoice::from_str(name) {
            Ok(choice) => {
                builder = builder.with_compaction(choice);
                builder = builder
                    .compaction_threshold(resolved.compaction_soft_tokens.unwrap_or(100_000));
            }
            Err(e) => tracing::warn!("{e}"),
        }
    }

    // Skills: workspace dir wins over user-global; the summary goes into
    // the system prompt and full bodies load through `load_skill`.
    let mut system_suffix = String::new();
    if resolved.skills_enabled {
        let mut roots = vec![(
            agentos_skills::SkillSource::Workspace,
            resolved.workspace.join(".agents").join("skills"),
        )];
        if resolved.use_global_skills {
            if let Ok(home) = std::env::var("HOME") {
                roots.push((
                    agentos_skills::SkillSource::Global,
                    PathBuf::from(home).join(".agents").join("skills"),
                ));
            }
        }
        let skill_tool = Arc::new(agentos_skills::LoadSkillTool::new(roots));
        system_suffix.push_str(&skill_tool.summary_for_prompt());
        builder = builder.with_tool(skill_tool);
    }
    // MCP servers: connect eagerly; failures degrade to a warning so one
    // broken server never blocks the agent.
    for (name, entry) in &resolved.mcp_servers {
        let config = agentos_mcp::client::McpServerConfig {
            name: name.clone(),
            command: entry.command.clone(),
            args: entry.args.clone(),
            env: entry.env.clone(),
        };
        match agentos_mcp::Client::connect(&config).await {
            Ok((client, descriptors)) => {
                let mut count = 0;
                for descriptor in &descriptors {
                    match agentos_mcp::tool::McpToolAdapter::from_descriptor(
                        client.clone(),
                        descriptor,
                    ) {
                        Ok(adapter) => {
                            builder = builder.with_tool(Arc::new(adapter));
                            count += 1;
                        }
                        Err(e) => tracing::warn!("mcp server {name}: bad descriptor: {e}"),
                    }
                }
                tracing::info!("mcp server {name}: {} tool(s) registered", count);
                mcp_clients.push(client);
            }
            Err(e) => {
                tracing::warn!("mcp server {name}: connect failed: {e}");
            }
        }
    }

    // Extended system prompt: base + skills catalog + subagent identity
    // sheet, assembled once.

    // Multi-agent: when `[agents]` configures identities, the coordinator
    // gets the `delegate` tool and an identity overview in its prompt.
    // A shared runtime runs children under the same policy engine.
    if let Some(agents) = &resolved.agents {
        let mut registry = agentos_multi::AgentRegistry::new();
        for (name, entry) in &agents.specs {
            let mut spec = agentos_multi::AgentSpec::new(name.clone());
            if let Some(model) = &entry.model {
                spec = spec.model(model.clone());
            }
            if let Some(system) = &entry.system {
                spec = spec.system(system.clone());
            }
            if let Some(turns) = entry.max_turns {
                spec = spec.max_turns(turns);
            }
            if entry.isolation.as_deref() == Some("git_worktree") {
                spec = spec.git_worktree();
            }
            for tool in entry.tools.iter().flatten() {
                spec = spec.tool(tool.clone());
            }
            if let Err(e) = registry.register(spec) {
                tracing::warn!("agent identity {name}: {e}");
            }
        }
        let (runtime, _) = agentos_multi::MultiAgentRuntime::with_default_factory(
            registry,
            agentos_multi::RuntimeLimits {
                max_concurrent: agents.max_concurrent,
                max_depth: agents.max_depth,
            },
        );
        builder = builder
            .with_tool(agentos_multi::delegate_tool(runtime.clone(), 0))
            .permission("delegate", Decision::Allow);
        system_suffix.push_str("\nRegistered subagents (delegate independent work to them):\n");
        for name in runtime.registry().names() {
            system_suffix.push_str(&format!("- {name}\n"));
        }
    }

    if !system_suffix.is_empty() {
        let base = format!(
            "You are {}, a coding agent working inside the workspace at {}.\n\
             Use the provided tools to read files and run commands before answering questions\n\
             about the repository. Keep changes minimal and explain what you did.",
            resolved.agent_name,
            resolved.workspace.display()
        );
        builder = builder.system_prompt(format!("{base}\n{system_suffix}"));
    }

    let interactive: Arc<dyn ApprovalHandler> =
        approvals.unwrap_or_else(|| Arc::new(InteractiveApproval));
    let handler: Arc<dyn ApprovalHandler> =
        if resolved.remember_approvals && resolved.permission_default != Decision::Allow {
            Arc::new(agentos::policies::CachingApproval::new(interactive))
        } else {
            interactive
        };
    builder = builder.with_approval_handler(handler);

    if let Some(store) = store {
        builder = builder.with_session_store(store);
    }
    // Generous context budget: fail fast before provider-side overflow.
    builder = builder.max_context_tokens(160_000);
    Ok(builder)
}

fn default_tool_names() -> Vec<&'static str> {
    vec![
        "read_file",
        "list_files",
        "write_file",
        "edit_file",
        "grep",
        "glob",
        "git_status",
        "git_diff",
        "git_commit",
        "shell",
    ]
}

fn default_tool_summaries() -> Vec<(&'static str, &'static str)> {
    vec![
        ("read_file", "Read a text file inside the workspace"),
        ("list_files", "List files in the workspace tree"),
        (
            "write_file",
            "Create or atomically replace a text file (mutates)",
        ),
        ("edit_file", "Exact string replacement in a file (mutates)"),
        ("grep", "Regex content search over text files"),
        ("glob", "Match paths with shell-style patterns"),
        ("git_status", "Show repository status (read-only)"),
        ("git_diff", "Show working-tree/staged diffs (read-only)"),
        ("git_commit", "Stage and commit changes (requires approval)"),
        (
            "shell",
            "Run a shell command inside the workspace (requires approval)",
        ),
    ]
}

async fn run_session_checked(agent: &Agent, session_id: SessionId, prompt: &str) -> Result<()> {
    let stream = agent
        .stream_resuming(session_id, prompt)
        .await
        .context("resuming agent run")?;
    print_event_stream(stream).await
}

async fn run_streaming(agent: &Agent, prompt: &str) -> Result<()> {
    let stream = agent.stream(prompt).await.context("starting agent run")?;
    print_event_stream(stream).await
}

async fn print_event_stream(mut stream: EventStream) -> Result<()> {
    let mut out = std::io::stdout();
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::ModelResponseChunk { text } => {
                let _ = out.write_all(text.as_bytes());
                let _ = out.flush();
            }
            AgentEvent::ToolCallRequested { call } => {
                let args = serde_json::to_string(&call.input).unwrap_or_else(|_| "{}".to_owned());
                writeln!(out, "\n→ {} {}", call.tool, truncate_for_display(&args))?;
                let _ = out.flush();
            }
            AgentEvent::ToolCallResolved { approved, .. } if !approved => {
                writeln!(out, "· tool call denied")?;
            }
            AgentEvent::ToolExecutionCompleted { duration_ms, .. } => {
                writeln!(out, "✓ ({duration_ms}ms)")?;
                let _ = out.flush();
            }
            AgentEvent::ToolExecutionFailed { error, .. } => {
                writeln!(out, "✗ {error}")?;
                let _ = out.flush();
            }
            AgentEvent::RunCompleted { usage, turns, .. } => {
                writeln!(out, "\n[done in {turns} turn(s), {} tokens]", usage.total())?;
            }
            AgentEvent::RunCancelled { .. } => {
                writeln!(out, "\n[run cancelled]")?;
            }
            AgentEvent::RunFailed { error, .. } => {
                return Err(anyhow::anyhow!("agent run failed: {error}"));
            }
            _ => {}
        }
    }
    Ok(())
}

async fn serve(
    host: Option<String>,
    port: Option<u16>,
    api_key_flag: Option<String>,
) -> Result<()> {
    use agentos_server::{ServerConfig, ServerState};

    // The server requires durable sessions so run events and session
    // detail are always available.
    let resolved =
        ResolvedConfig::resolve(None, None, None, false, false).map_err(|e| anyhow::anyhow!(e))?;
    let store = open_session_store(&resolved)
        .await
        .ok_or_else(|| anyhow::anyhow!("the server requires sessions; enable [sessions]"))?;

    // Without credentials the server still starts (health/tools/models
    // work); runs will fail clearly until a key is configured. The
    // decision is provider-neutral: any configured provider instance or
    // family credential counts, and nothing unconfigured is silently
    // started.
    let has_any_provider = !resolved.providers.is_empty()
        || std::env::var("OPENAI_API_KEY").is_ok_and(|v| !v.is_empty())
        || std::env::var("ANTHROPIC_API_KEY").is_ok_and(|v| !v.is_empty());
    let mut resolved_for_agent = resolved.clone();
    let fallback_mock = resolved_for_agent.model.is_none() && !has_any_provider;
    if fallback_mock {
        eprintln!(
            "warning: no model and no provider credentials configured — running with the \
             built-in mock provider; health/tools endpoints still work"
        );
        resolved_for_agent.model = Some("mock/server".into());
    }
    if !fallback_mock && resolved_for_agent.model.is_none() {
        return Err(anyhow::anyhow!(
            "no default model configured; set `model` in agentos.jsonc, pass --model, \
             or set AGENTOS_MODEL (example: openai/gpt-5, anthropic/claude-sonnet-4-5)"
        ));
    }

    let agent = if fallback_mock {
        build_agent_builder(&resolved_for_agent, Some(store.clone()), None)
            .await?
            .with_mock_provider(vec![])
            .build()
            .context("building agent")?
    } else {
        build_agent(&resolved_for_agent, Some(store.clone())).await?
    };

    let api_key = api_key_flag
        .or_else(|| std::env::var("AGENTOS_API_KEY").ok())
        .or_else(|| {
            agentos::Config::load(&resolved.workspace)
                .ok()
                .and_then(|c| c.server.and_then(|s| s.api_key))
        });
    if api_key.is_none() {
        eprintln!(
            "warning: no api key configured — the server accepts unauthenticated local requests"
        );
    }

    let host = host
        .or_else(|| {
            agentos::Config::load(&resolved.workspace)
                .ok()
                .and_then(|c| c.server.and_then(|s| s.host))
        })
        .unwrap_or_else(|| "127.0.0.1".into());
    let port = port
        .or_else(|| {
            agentos::Config::load(&resolved.workspace)
                .ok()
                .and_then(|c| c.server.and_then(|s| s.port))
        })
        .unwrap_or(8089);

    let state = Arc::new(ServerState::new(ServerConfig {
        agent,
        store,
        api_key,
    }));
    let app = agentos_server::routes::router(state);

    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .with_context(|| format!("binding {host}:{port}"))?;
    println!("agentos server listening on http://{host}:{port}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server loop")?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

async fn agents_list() -> Result<()> {
    let resolved =
        ResolvedConfig::resolve(None, None, None, false, false).map_err(|e| anyhow::anyhow!(e))?;
    match resolved.agents {
        None => {
            println!("no subagent identities configured ([agents] in agentos.toml)");
        }
        Some(agents) => {
            println!(
                "runtime limits: max_concurrent={}, max_depth={}",
                agents.max_concurrent, agents.max_depth
            );
            for (name, entry) in &agents.specs {
                println!(
                    "- {name}{}{}{}",
                    entry
                        .model
                        .as_deref()
                        .map(|m| format!(" | model={m}"))
                        .unwrap_or_default(),
                    entry
                        .isolation
                        .as_deref()
                        .map(|i| format!(" | isolation={i}"))
                        .unwrap_or_default(),
                    entry
                        .max_turns
                        .map(|t| format!(" | max_turns={t}"))
                        .unwrap_or_default(),
                );
            }
        }
    }
    Ok(())
}

async fn mcp_list() -> Result<()> {
    let resolved =
        ResolvedConfig::resolve(None, None, None, false, false).map_err(|e| anyhow::anyhow!(e))?;
    if resolved.mcp_servers.is_empty() {
        println!("no MCP servers configured ([mcp.servers] in agentos.toml)");
        return Ok(());
    }
    for (name, entry) in &resolved.mcp_servers {
        println!("{name} — {}", entry.command);
        let config = agentos_mcp::client::McpServerConfig {
            name: name.clone(),
            command: entry.command.clone(),
            args: entry.args.clone(),
            env: entry.env.clone(),
        };
        match agentos_mcp::Client::connect(&config).await {
            Ok((client, descriptors)) => {
                for descriptor in &descriptors {
                    match agentos_mcp::tool::McpToolAdapter::from_descriptor(
                        client.clone(),
                        descriptor,
                    ) {
                        Ok(adapter) => {
                            println!(
                                "  {:<28} {}",
                                adapter.qualified_name(),
                                adapter.description()
                            );
                        }
                        Err(e) => println!("  (bad descriptor: {e})"),
                    }
                }
                client.shutdown().await;
            }
            Err(e) => println!("  (connect failed: {e})"),
        }
    }
    Ok(())
}

async fn session_command(command: SessionCommand) -> Result<()> {
    let resolved =
        ResolvedConfig::resolve(None, None, None, false, false).map_err(|e| anyhow::anyhow!(e))?;
    if !resolved.sessions_enabled {
        anyhow::bail!("sessions are disabled in configuration");
    }
    let store = agentos::session::sqlite::SqliteSessionStore::open(&resolved.session_db)
        .await
        .context("opening session store")?;

    match command {
        SessionCommand::List => {
            let sessions = store.list_sessions().await.context("listing sessions")?;
            if sessions.is_empty() {
                println!("(no sessions)");
                return Ok(());
            }
            println!("sessions in {}:", resolved.session_db.display());
            for session in sessions {
                println!(
                    "  {}  {:<40} {} msg(s)",
                    session.id,
                    truncate_for_display(&session.title),
                    session.message_count
                );
            }
            Ok(())
        }
        SessionCommand::Show { id } => {
            let session_id = parse_session_id(&id)?;
            let messages = store
                .load_messages(session_id)
                .await
                .map_err(|_| anyhow::anyhow!("session {id} not found"))?;
            println!("session {id} — {} message(s):", messages.len());
            for message in messages {
                let text = message.text();
                let preview = truncate_for_display(text.trim());
                if preview.is_empty() {
                    continue;
                }
                writeln!(std::io::stdout(), "[{}] {}", message.role.as_str(), preview)?;
            }
            Ok(())
        }
    }
}

async fn repl(resume: Option<SessionId>) -> Result<()> {
    println!("agentos {} — interactive mode", env!("CARGO_PKG_VERSION"));
    let mut resolved = match ResolvedConfig::resolve(None, None, None, false, false) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    };
    let store = open_session_store(&resolved).await;
    if resume.is_some() && store.is_none() {
        anyhow::bail!("sessions are disabled; cannot resume a session");
    }
    // Model selection may be deferred: the REPL starts even when no model
    // is configured yet (`/model` lists and selects; see below).
    let mut agent: Option<Arc<Agent>> = match try_build_agent(&resolved, store.clone()).await {
        Ok(Some(agent)) => Some(Arc::new(agent)),
        Ok(None) => None,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    };

    println!(
        "Type a prompt, /exit to quit. Permissions: default={:?}, remember={}",
        resolved.permission_default, resolved.remember_approvals
    );
    println!();
    if agent.is_none() {
        println!(
            "no model selected yet — run /model to list options, then /model <provider/model-id>"
        );
        println!();
    }

    let mut current_session: Option<SessionId> = resume;
    if let Some(session) = current_session {
        println!("resuming session {session}");
    }

    loop {
        print!("» ");
        let _ = std::io::stdout().flush();
        let line = read_line().await.unwrap_or_default();
        let line = line.trim().to_owned();
        if line.is_empty() {
            continue;
        }
        match line.as_str() {
            "/exit" | "/quit" | ":q" => break,
            "/session" => match current_session {
                Some(session) => println!("{session}"),
                None => println!("(no session yet)"),
            },
            "/help" => {
                println!(
                    "/exit — quit; /model — list or select the model; /session — show current \
                     session id; anything else is a prompt"
                );
            }
            spec if spec == "/model" || spec.starts_with("/model ") => {
                let argument = spec.strip_prefix("/model").unwrap_or("").trim();
                handle_model_command(argument, &mut resolved, store.clone(), &mut agent).await;
            }
            _ => {
                let Some(agent) = agent.as_ref() else {
                    println!(
                        "no model selected yet — run /model to list options, then /model \
                         <provider/model-id>"
                    );
                    continue;
                };
                // First prompt opens a durable session when persistence is
                // configured; every later prompt continues it.
                if current_session.is_none() {
                    if let Some(store) = store.as_ref() {
                        let title: String = line.trim_start().chars().take(80).collect();
                        match store.create_session(&title).await {
                            Ok(session) => current_session = Some(session),
                            Err(e) => {
                                eprintln!("error: {e:#}");
                                continue;
                            }
                        }
                    }
                }
                let outcome = match current_session {
                    Some(session) => agent.stream_resuming(session, &line).await,
                    None => agent.stream(&line).await,
                };
                match outcome {
                    Ok(stream) => {
                        if let Err(e) = print_event_stream(stream).await {
                            eprintln!("error: {e:#}");
                        }
                    }
                    Err(e) => eprintln!("error: {e:#}"),
                }
            }
        }
        println!();
    }
    Ok(())
}

fn truncate_for_display(s: &str) -> String {
    if s.len() <= 120 {
        s.to_owned()
    } else {
        format!("{}…", &s[..120.min(s.len())])
    }
}

async fn doctor() -> Result<()> {
    let mut ok = true;
    let check = |name: &str, pass: bool, detail: &str, ok: &mut bool| {
        let status = if pass { "ok" } else { "FAIL" };
        println!("{status:<6} {name}: {detail}");
        if !pass {
            *ok = false;
        }
    };
    let ws = std::fs::canonicalize(".");
    check(
        "workspace",
        ws.is_ok(),
        &ws.map(|p| format!("{}", p.display()))
            .unwrap_or_else(|e| format!("{e}")),
        &mut ok,
    );
    let git_ok = std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    check("git", git_ok, "git binary available", &mut ok);
    let resolved = ResolvedConfig::resolve(None, None, None, false, false);
    match resolved {
        Ok(resolved) => {
            // Provider-neutral credential check: every configured provider
            // instance must be able to resolve its credential; when no
            // instances are configured, at least one family credential is
            // expected (fail-fast for `provider test` flows).
            let mut providers_ok = true;
            let mut provider_detail: Vec<String> = Vec::new();
            for (instance, entry) in &resolved.providers {
                match resolve_provider_credential(entry) {
                    Ok(Some(env)) => provider_detail.push(format!(
                        "{instance}: credential from {env} ({})", // CFG value redacted
                        entry.base_url.clone().unwrap_or_default()
                    )),
                    Ok(None) => provider_detail.push(format!(
                        "{instance}: no credential required ({})",
                        entry.base_url.clone().unwrap_or_default()
                    )),
                    Err(env) => {
                        providers_ok = false;
                        provider_detail.push(format!("{instance}: MISSING credential env {env}"));
                    }
                }
            }
            if resolved.providers.is_empty() {
                let any_key = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY"]
                    .iter()
                    .any(|env| std::env::var(env).map(|v| !v.is_empty()).unwrap_or(false));
                check(
                    "providers",
                    any_key,
                    if any_key {
                        "no instances configured; family credential available (set `model` \
                         in agentos.jsonc or use --model)"
                    } else {
                        "no providers configured; set apiKeyEnv + baseURL entries in \
                         agentos.jsonc"
                    },
                    &mut ok,
                );
            } else {
                check(
                    "providers",
                    providers_ok,
                    &provider_detail.join("; "),
                    &mut ok,
                );
            }

            let mut sessions_ok = true;
            let detail = if resolved.sessions_enabled {
                if let Some(parent) = resolved.session_db.parent() {
                    let _ = std::fs::create_dir_all(parent);
                    sessions_ok = parent.is_dir();
                }
                format!("store ready at {}", resolved.session_db.display())
            } else {
                "disabled".to_owned()
            };
            check("sessions", sessions_ok, &detail, &mut ok);
            let model = match &resolved.model {
                Some(model) => model.to_string(),
                None => "unset; set `model` in agentos.jsonc or --model".to_owned(),
            };
            check("model", resolved.model.is_some(), &model, &mut ok);
        }
        Err(e) => check("config", false, &e, &mut ok),
    }
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

/// `/model` in the REPL: with no argument, lists the inventory of every
/// configured provider instance; with `<provider>/<model-id>` selects it
/// and validates the choice by rebuilding the agent.
async fn handle_model_command(
    argument: &str,
    resolved: &mut ResolvedConfig,
    store: Option<Arc<dyn SessionStore>>,
    agent: &mut Option<Arc<Agent>>,
) {
    if argument.is_empty() {
        print_model_inventory(resolved).await;
        return;
    }
    if argument.split('/').count() != 2 {
        println!("usage: /model <provider>/<model-id> — run /model to list options");
        return;
    }
    let previous = resolved.model.clone();
    resolved.model = Some(argument.to_owned());
    match try_build_agent(resolved, store.clone()).await {
        Ok(Some(new_agent)) => {
            *agent = Some(Arc::new(new_agent));
            println!("model set to {argument}");
        }
        outcome => {
            resolved.model = previous;
            let error = outcome
                .err()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "agent build unexpectedly skipped model selection".to_owned());
            eprintln!("error: cannot select {argument:?}: {error}");
        }
    }
}

/// Lists the model inventory of every configured provider instance, so
/// `provider/model-id` specs can be copied from the output.
async fn print_model_inventory(resolved: &ResolvedConfig) {
    println!(
        "current model: {}",
        resolved.model.as_deref().unwrap_or("(unset)")
    );
    if resolved.providers.is_empty() {
        println!("no provider instances configured in agentos.jsonc; run `agentos provider add`");
        return;
    }
    for (instance, entry) in &resolved.providers {
        println!("\n{instance}:");
        match agentos::config::construct_provider(instance, entry) {
            Ok(provider) => match provider.list_models().await {
                Ok(models) if !models.is_empty() => {
                    for model in &models {
                        println!("  {instance}/{model}");
                    }
                }
                _ => println!(
                    "  (no inventory available; reference models explicitly as \
                     {instance}/<model-id>)"
                ),
            },
            Err(e) => println!("  (misconfigured: {e})"),
        }
    }
}

/// Model listing. Discovery is per provider instance and only performed
/// when the endpoint exposes an inventory (`modelDiscovery` capability);
/// providers without discovery produce an actionable note instead of an
/// error.
async fn models_list(provider: Option<String>) -> Result<()> {
    let resolved =
        ResolvedConfig::resolve(None, None, None, false, false).map_err(|e| anyhow::anyhow!(e))?;
    if resolved.providers.is_empty() {
        eprintln!(
            "no provider instances configured in agentos.jsonc; run `agentos provider add` \
             or edit agentos.jsonc"
        );
        return Ok(());
    }
    let mut instances: Vec<String> = resolved.providers.keys().cloned().collect();
    if let Some(provider) = provider.as_deref() {
        if !resolved.providers.contains_key(provider) {
            return Err(anyhow::anyhow!(
                "unknown provider instance {provider:?}; configured: {}",
                instances.join(", ")
            ));
        }
        instances = vec![provider.to_owned()];
    }
    println!(
        "default model: {}",
        resolved.model.as_deref().unwrap_or("(unset)")
    );
    for instance in instances {
        let entry = &resolved.providers[&instance];
        let provider = agentos::config::construct_provider(&instance, entry)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        match provider.list_models().await {
            Ok(models) if models.is_empty() => {
                println!("\n{instance}: (empty inventory)");
            }
            Ok(models) => {
                println!("\n{instance} ({} model(s)):", models.len());
                for model in &models {
                    println!("  {instance}/{model}");
                }
            }
            Err(e) => {
                println!(
                    "\n{instance}: discovery unavailable — {e}; reference models \
                          explicitly in specs like {instance}/<model-id>"
                );
            }
        }
    }
    Ok(())
}

async fn provider_list() -> Result<()> {
    let resolved =
        ResolvedConfig::resolve(None, None, None, false, false).map_err(|e| anyhow::anyhow!(e))?;
    if resolved.providers.is_empty() {
        eprintln!(
            "no provider instances configured; run `agentos provider add` to create \
             agentos.jsonc"
        );
        return Ok(());
    }
    println!("configured provider instances:");
    for (instance, entry) in &resolved.providers {
        let kind = format!("{:?}", entry.kind);
        let credential = resolve_provider_credential(entry);
        let credential = match credential {
            Ok(Some(env)) => format!("credential env {env} ok"),
            Ok(None) => "no credential required".to_owned(),
            Err(env) => format!("MISSING credential env {env}"),
        };
        println!(
            "  {:<16} type={:<17} base={} {}",
            instance,
            kind,
            entry.base_url.clone().unwrap_or_default(),
            credential
        );
    }
    Ok(())
}

async fn provider_add(
    name: String,
    kind: String,
    base_url: Option<String>,
    api_key_env: Option<String>,
    default_model: Option<String>,
) -> Result<()> {
    let entry = agentos::config::ProviderEntry {
        kind: Some(kind.as_str().parse().map_err(|_| {
            anyhow::anyhow!(
                "invalid provider type {kind:?}; expected openai, \
                                     anthropic or openai-compatible"
            )
        })?),
        base_url,
        api_key_env,
        api_key: None,
        headers: None,
        capabilities: None,
    };
    agentos::config::construct_provider(&name, &entry).map_err(|e| anyhow::anyhow!("{e}"))?;

    let path = PathBuf::from("agentos.jsonc");
    if path.is_file() {
        return Err(anyhow::anyhow!(
            "agentos.jsonc already exists; to add an instance without destroying comments, \
             edit the file and add under \"providers\":\n{{
               \"{name}\": {{
                 \"type\": \"{kind}\",
                 \"baseURL\": \"{}\",
                 \"apiKeyEnv\": \"{}\"
               }}
             }}",
            entry.base_url.clone().unwrap_or_default(),
            entry.api_key_env.as_deref().unwrap_or("(unset)")
        ));
    }

    let mut content = String::from(
        "// AgentOS configuration (JSONC: comments and trailing commas allowed).\n\
         // Rerun `agentos provider add ...` only to recreate this file; edit it\n\
         // by hand afterwards.\n\
         // Docs: docs/guides/configuration.md\n\
         {\n",
    );

    if let Some(model) = &default_model {
        content.push_str(&format!("  \"model\": \"{model}\",\n"));
    }
    content.push_str("  \"providers\": {\n");
    content.push_str(&format!("    \"{name}\": {{\n"));
    if let Some(kind_json) = entry.kind.map(|kind| kind.as_config_str()) {
        content.push_str(&format!("      \"type\": \"{kind_json}\",\n"));
    }
    if let Some(base_url) = &entry.base_url {
        content.push_str(&format!("      \"baseURL\": \"{base_url}\",\n"));
    }
    if let Some(env) = &entry.api_key_env {
        content.push_str(&format!("      \"apiKeyEnv\": \"{env}\",\n"));
    }
    content.push_str("    },\n");
    content.push_str("  },\n");
    content.push_str("}\n");

    std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
    println!("wrote {} with provider instance {name}", path.display());
    Ok(())
}

/// Resolves the credential environment variable name for a provider
/// instance without exposing the value. `Ok(None)` = instance needs no
/// credential; `Err(env)` = the env var is missing/empty.
fn resolve_provider_credential(
    entry: &agentos::config::ProviderEntry,
) -> std::result::Result<Option<String>, String> {
    let env = entry.api_key_env.clone().or_else(|| match entry.kind {
        Some(agentos::config::ProviderKind::Openai) => Some("OPENAI_API_KEY".to_owned()),
        Some(agentos::config::ProviderKind::Anthropic) => Some("ANTHROPIC_API_KEY".to_owned()),
        _ => None,
    });
    match env {
        Some(env) => match std::env::var(&env) {
            Ok(value) if !value.is_empty() => Ok(Some(env)),
            _ => Err(env.to_string()),
        },
        None => Ok(None),
    }
}

/// Verifies a configured provider instance with one real inference
/// request (a tiny "ping" completion). Messages "reach the endpoint and
/// respond" is the only guarantee offered; capability verification
/// beyond this requires a capable workload from the operator.
async fn provider_test(name: String, model_flag: Option<String>) -> Result<()> {
    let resolved =
        ResolvedConfig::resolve(None, None, None, false, false).map_err(|e| anyhow::anyhow!(e))?;
    let entry = resolved.providers.get(&name).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown provider instance {name:?}; configured: {}",
            resolved
                .providers
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let provider =
        agentos::config::construct_provider(&name, entry).map_err(|e| anyhow::anyhow!("{e}"))?;
    let model = match model_flag {
        Some(model) => model,
        None => {
            return Err(anyhow::anyhow!(
                "provider test needs an explicit model id: `agentos provider test {name} \
                 --model <model-id>`"
            ));
        }
    };
    let request = agentos_core::model::ModelRequest {
        model: model.clone(),
        system: None,
        messages: vec![agentos_core::Message::user_text("Respond with exactly: ok")],
        tools: vec![],
        max_output_tokens: 16,
        temperature: None,
    };
    println!(
        "testing {name}; endpoint {} model {model}",
        entry.base_url.clone().unwrap_or_default()
    );
    let mut stream = provider
        .complete_stream(request)
        .await
        .map_err(|e| anyhow::anyhow!("provider request failed: {e}"))?;
    use futures::StreamExt;
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        match event {
            Ok(agentos_core::model::ProviderEvent::TextDelta { text: delta, .. }) => {
                text.push_str(&delta);
            }
            Ok(agentos_core::model::ProviderEvent::Completed { .. }) => break,
            Ok(_) => {}
            Err(e) => {
                return Err(anyhow::anyhow!("stream failed: {e}"));
            }
        }
    }
    println!("ok; responded: {}", truncate_for_display(text.trim()));
    Ok(())
}

async fn read_line() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        let mut buf = String::new();
        match std::io::stdin().read_line(&mut buf) {
            Ok(0) => None,
            Ok(_) => Some(buf),
            Err(_) => None,
        }
    })
    .await
    .unwrap_or(None)
}
