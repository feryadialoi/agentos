//! `agentos eval versus`: AgentOS against Claude Code.

use std::path::{Path, PathBuf};

use agentos_eval::versus::{Comparison, Limits, Outcome, Plan, Programs, Report, content_hash};
use agentos_eval::{ScenarioRegistry, SuiteSpec};
use anyhow::{Context as _, Result, bail};

pub struct Options {
    pub suite: String,
    pub model: String,
    pub trials: u32,
    pub only: Vec<String>,
    pub name: Option<String>,
    pub limits: Limits,
    pub scenarios: PathBuf,
    pub yes: bool,
}

fn folder(name: &str) -> PathBuf {
    Path::new(".agentos/eval/versus").join(name)
}

pub async fn run(options: Options) -> Result<()> {
    if !options.model.starts_with("claude-") {
        // An alias such as `sonnet` can mean another model for each program.
        bail!("--model needs the full id, such as claude-sonnet-5-6");
    }
    let registry = ScenarioRegistry::load_directory(&options.scenarios)?;
    let suites = std::fs::read_to_string(options.scenarios.join(".suites.jsonc"))
        .context("reading .suites.jsonc")?;
    let suites: Vec<SuiteSpec> = json5::from_str(&suites).context("parsing .suites.jsonc")?;
    let suite = suites
        .iter()
        .find(|suite| suite.id == options.suite)
        .with_context(|| format!("unknown suite {:?}", options.suite))?;
    let mut scenarios: Vec<_> = registry
        .resolve_suite(suite)?
        .into_iter()
        .cloned()
        .collect();
    if !options.only.is_empty() {
        scenarios.retain(|scenario| options.only.contains(&scenario.manifest.id));
        if scenarios.len() != options.only.len() {
            bail!("--only names a scenario that is not in {}", options.suite);
        }
    }

    // The very programs a person uses: this one, and the `claude` in PATH.
    let claude = agentos_provider::claude_code::status("claude").map_err(|e| anyhow::anyhow!(e))?;
    if claude.login.is_none() {
        bail!("Claude Code is signed out; run `claude` and sign in");
    }
    let programs = Programs {
        agentos: std::env::current_exe()?,
        claude: "claude".into(),
    };
    let plan = Plan {
        suite: options.suite.clone(),
        model: options.model.clone(),
        trials: options.trials,
        scenarios: scenarios
            .iter()
            .map(|scenario| Ok((scenario.manifest.id.clone(), content_hash(scenario)?)))
            .collect::<Result<_>>()?,
        agentos_version: agentos_server::VERSION.to_owned(),
        claude_version: claude
            .version
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned(),
    };
    let name = options
        .name
        .unwrap_or_else(|| format!("{}-{}", options.suite, options.model));
    let folder = folder(&name);
    let runs = plan.scenarios.len() as u32 * plan.trials * 2;
    if !options.yes {
        let known = folder.join("plan.json").exists();
        let open = if known {
            Comparison::open(&folder, plan)?.open_runs().len() as u32
        } else {
            runs
        };
        println!(
            "{open} of {runs} runs to do: {} scenarios, {} runs each, on both sides, with {}.\n\
             They count towards your Claude plan. Start with --yes.",
            scenarios.len(),
            options.trials,
            options.model
        );
        return Ok(());
    }

    let mut comparison = Comparison::open(&folder, plan)?;
    println!("{} runs to do", comparison.open_runs().len());
    let stopped = comparison
        .go(&scenarios, &programs, options.limits, |run, left| {
            let outcome = match run.outcome {
                Outcome::Solved => "solved",
                Outcome::Failed => "failed",
                Outcome::NotCounted => "not counted",
            };
            println!(
                "{} run {} {}: {outcome}, {:.0} s, {} tool calls, {} new + {} cached + {} output \
                 tokens; {left} to go",
                run.scenario,
                run.trial + 1,
                run.side.as_str(),
                run.duration_ms as f64 / 1000.0,
                run.tool_calls,
                run.tokens.new_input,
                run.tokens.cached_input,
                run.tokens.output
            );
            for why in &run.why {
                println!("    {}", why.chars().take(300).collect::<String>());
            }
        })
        .await?;
    if let Some(why) = stopped {
        println!("Stopped: {why}. The same command goes on from here.");
    }
    show(&name, &comparison, &folder)
}

pub fn report(name: &str) -> Result<()> {
    let folder = folder(name);
    let comparison = Comparison::load(&folder)?;
    show(name, &comparison, &folder)
}

fn show(name: &str, comparison: &Comparison, folder: &Path) -> Result<()> {
    let text = Report::of(comparison).markdown(comparison);
    let file = folder.join("report.md");
    std::fs::write(&file, &text)?;
    println!("\n{text}\nSaved as {} (comparison {name})", file.display());
    Ok(())
}
