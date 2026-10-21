//! The `agentos` command-line coding agent.

mod approval;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use futures::StreamExt;

use agentos::Agent;
use agentos::policies::SideEffectPolicy;
use agentos::prelude::*;

use crate::approval::InteractiveApproval;

/// Inspect this repository, invoke tools, and produce a grounded answer.
#[derive(Parser)]
#[command(name = "agentos", version, about = "Rust-native coding agent")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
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
        #[arg(long, default_value_t = 32)]
        max_turns: u32,
    },
    /// List registered tools.
    Tools,
    /// Show provider and model information.
    Models,
    /// Check that the environment is ready.
    Doctor,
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
            max_turns,
        }) => {
            let agent = build_agent(model, workspace, auto_approve, max_turns, false).await?;
            run_streaming(&agent, &prompt).await
        }
        Some(Command::Tools) => {
            let agent = build_agent(None, None, false, 8, true).await?;
            println!("Default tools registered for this workspace:");
            for (name, description) in default_tool_summaries(&agent) {
                println!("  {:<12} {}", name, description);
            }
            Ok(())
        }
        Some(Command::Models) => {
            println!("Providers:");
            println!("  anthropic (built-in) — inherits ANTHROPIC_API_KEY");
            println!(
                "Default model: {} (override with --model or AGENTOS_MODEL)",
                agentos::builder::DEFAULT_MODEL
            );
            match std::env::var("AGENTOS_MODEL") {
                Ok(value) => println!("AGENTOS_MODEL: {value}"),
                Err(_) => println!("AGENTOS_MODEL: (not set)"),
            }
            Ok(())
        }
        Some(Command::Doctor) => doctor(),
        None => repl().await,
    }
}

async fn build_agent(
    model: Option<String>,
    workspace: Option<PathBuf>,
    auto_approve: bool,
    max_turns: u32,
    allow_mock: bool,
) -> Result<Agent> {
    let model = model.or_else(|| std::env::var("AGENTOS_MODEL").ok());
    let model = match model {
        Some(model) => model,
        None if allow_mock => "mock/introspection".to_owned(),
        None => agentos::builder::DEFAULT_MODEL.to_owned(),
    };

    let mut builder = Agent::builder().name("agentos-cli").model(model);
    if let Some(root) = workspace {
        builder = builder.workspace(root);
    }
    builder = builder
        .with_default_tools()
        .with_policy(Arc::new(SideEffectPolicy))
        .max_turns(max_turns);

    if allow_mock {
        // Introspection commands never invoke the model; a mock provider
        // satisfies resolution without credentials.
        builder = builder.with_mock_provider(vec![]);
    }

    if auto_approve {
        builder = builder.auto_approve_all();
    } else {
        builder = builder.with_approval_handler(Arc::new(InteractiveApproval));
    }

    builder.build().context("building agent")
}

async fn run_streaming(agent: &Agent, prompt: &str) -> Result<()> {
    let stream = agent.stream(prompt).await.context("starting agent run")?;

    let mut out = std::io::stdout();
    let mut stream = std::pin::pin!(stream);
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::ModelResponseChunk { text } => {
                let _ = out.write_all(text.as_bytes());
                let _ = out.flush();
            }
            AgentEvent::ToolCallRequested { call } => {
                let input = serde_json::to_string(&call.input).unwrap_or_else(|_| "{}".into());
                writeln!(out, "\n→ {} {}", call.tool, truncate_for_display(&input))?;
                let _ = out.flush();
            }
            AgentEvent::ToolApprovalRequested { .. } => {}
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

async fn run_once(agent: &Agent, prompt: &str) -> Result<()> {
    run_streaming(agent, prompt).await
}

async fn repl() -> Result<()> {
    println!("agentos {} — interactive mode", env!("CARGO_PKG_VERSION"));
    println!("Type a prompt, or /exit to quit. Requires ANTHROPIC_API_KEY.\n");

    let agent = match build_agent(None, None, false, 32, false).await {
        Ok(agent) => Arc::new(agent),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    };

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
            "/help" => {
                println!("/exit — quit; /help — this message; anything else is a prompt");
                continue;
            }
            _ => {}
        }

        if let Err(e) = run_once(&agent, &line).await {
            eprintln!("error: {e:#}");
        }
        println!();
    }
    Ok(())
}

fn doctor() -> Result<()> {
    let mut ok = true;
    let check = |name: &str, pass: bool, detail: &str, ok: &mut bool| {
        let status = if pass { "ok" } else { "FAIL" };
        println!("{status:<6} {name}: {detail}");
        if !pass {
            *ok = false;
        }
    };
    check(
        "api-key",
        std::env::var("ANTHROPIC_API_KEY")
            .map(|v| !v.is_empty())
            .unwrap_or(false),
        "ANTHROPIC_API_KEY present",
        &mut ok,
    );
    let ws = std::fs::canonicalize(".");
    check(
        "workspace",
        ws.is_ok(),
        &ws.map(|p| format!("{}", p.display()))
            .unwrap_or_else(|e| format!("{e}")),
        &mut ok,
    );
    check(
        "default-model",
        true,
        agentos::builder::DEFAULT_MODEL,
        &mut ok,
    );
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

fn default_tool_summaries(_agent: &Agent) -> Vec<(String, String)> {
    vec![
        (
            "read_file".into(),
            "Read a file inside the workspace".into(),
        ),
        (
            "list_files".into(),
            "List files in the workspace tree".into(),
        ),
        #[cfg(unix)]
        (
            "shell".into(),
            "Run a shell command inside the workspace (asks)".into(),
        ),
    ]
}

fn truncate_for_display(s: &str) -> String {
    if s.len() <= 120 {
        s.to_owned()
    } else {
        format!("{}…", &s[..120.min(s.len())])
    }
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
