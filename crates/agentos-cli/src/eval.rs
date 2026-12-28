//! `agentos eval` subcommands (v0.6): scenario listing, controlled
//! runs with budgets, report rendering, regression comparison and
//! explicit baseline promotion (ADR 0018–0025).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use tokio_util::sync::CancellationToken;

use agentos_eval as eval;
use agentos_eval::{
    GateState, PriceTable, RunBudget, RunBudgetState, ScenarioRegistry, SuiteSpec, compare_runs,
};

use crate::{BaselineCommand, EvalCommand};

/// Main dispatch for the eval group.
pub async fn dispatch(command: EvalCommand) -> Result<()> {
    match command {
        EvalCommand::List { scenarios } => list(&scenarios),
        EvalCommand::Run {
            scenario,
            suite,
            scenarios,
            trials,
            model,
            max_trials,
            prices,
            concurrency,
        } => {
            run(
                scenario,
                suite,
                &scenarios,
                trials,
                model,
                max_trials,
                prices,
                concurrency,
            )
            .await
        }
        #[cfg(unix)]
        EvalCommand::Versus {
            suite,
            model,
            trials,
            only,
            name,
            max_runs,
            max_tokens,
            scenarios,
            yes,
        } => {
            crate::versus_cmd::run(crate::versus_cmd::Options {
                suite,
                model,
                trials,
                only,
                name,
                limits: agentos_eval::versus::Limits {
                    max_runs,
                    max_tokens,
                },
                scenarios,
                yes,
            })
            .await
        }
        #[cfg(unix)]
        EvalCommand::VersusReport { name } => crate::versus_cmd::report(&name),
        #[cfg(not(unix))]
        EvalCommand::Versus { .. } | EvalCommand::VersusReport { .. } => {
            bail!("the comparison needs macOS or Linux")
        }
        EvalCommand::Report { run, format } => report(&run, &format),
        EvalCommand::Compare {
            baseline,
            candidate,
            policy,
        } => compare(&baseline, &candidate, policy.as_deref()),
        EvalCommand::Baseline { command } => match command {
            BaselineCommand::Promote { run } => promote(&run),
        },
    }
}

fn list(scenarios_dir: &Path) -> Result<()> {
    let registry =
        ScenarioRegistry::load_directory(scenarios_dir).context("loading scenario registry")?;
    println!(
        "{} scenario(s) in {}",
        registry.len(),
        scenarios_dir.display()
    );
    let mut by_category: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for id in registry.ids() {
        let loaded = registry.get(id).expect("ids enumerated from the registry");
        by_category
            .entry(loaded.manifest.category.dotted_name())
            .or_default()
            .push(id);
    }
    for (category, ids) in by_category {
        println!("  {category}:");
        for id in ids {
            let manifest = registry.manifest(id)?;
            let agent = match &manifest.agent {
                agentos_eval::AgentSpec::Mock { .. } => "mock".to_owned(),
                agentos_eval::AgentSpec::Model { model, .. } => model.clone(),
                agentos_eval::AgentSpec::Versus => "versus".to_owned(),
            };
            println!("    {id} ({} — {agent})", manifest.name);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // mirrors runner::agent's precedent
async fn run(
    scenario_id: Option<String>,
    suite_id: Option<String>,
    scenarios_dir: &Path,
    trials: u32,
    model_override: Option<String>,
    max_trials: u32,
    prices: Option<String>,
    concurrency: usize,
) -> Result<()> {
    if scenario_id.is_some() && suite_id.is_some() {
        bail!("use --scenario or --suite, not both");
    }
    let registry =
        ScenarioRegistry::load_directory(scenarios_dir).context("loading scenario registry")?;

    let scope: Vec<String> = match (scenario_id, suite_id) {
        (Some(id), _) => vec![id],
        (_, Some(suite)) => {
            let path = scenarios_dir.join(".suites.jsonc");
            let suites: Vec<SuiteSpec> = std::fs::read_to_string(&path)
                .ok()
                .map(|text| json5::from_str(&text).context("parsing .suites.jsonc"))
                .transpose()?
                .unwrap_or_default();
            let suite = suites
                .iter()
                .find(|spec| spec.id == suite)
                .with_context(|| format!("unknown suite {suite:?}"))?;
            registry
                .resolve_suite(suite)?
                .iter()
                .map(|s| s.manifest.id.clone())
                .collect()
        }
        (None, None) => bail!("one of --scenario or --suite is required"),
    };

    let price_table = prices.map(|spec| parse_prices(&spec)).transpose()?;
    let budget = RunBudget {
        max_trials,
        ..RunBudget::default()
    };
    let mut runner = eval::ScenarioRunner::new(
        Arc::new(RunBudgetState::new(&budget)),
        CancellationToken::new(),
        price_table,
    );
    runner.concurrency = concurrency;

    let run_id = format!("run-{}", uuid::Uuid::now_v7());
    let started = Instant::now();
    let mut persisted = Vec::new();
    for scenario_id in &scope {
        let scenario = registry
            .get(scenario_id)
            .with_context(|| format!("unknown scenario {scenario_id:?}"))?
            .clone();
        // Model override wins over the scenario's reserved agent spec
        // (provider instance, when declared, is carried over).
        let effective = if let Some(model) = &model_override {
            let mut manifest = scenario.manifest.clone();
            manifest.agent = match &scenario.manifest.agent {
                agentos_eval::AgentSpec::Model { provider, .. } => agentos_eval::AgentSpec::Model {
                    model: model.clone(),
                    provider: provider.clone(),
                },
                agentos_eval::AgentSpec::Mock { turns } => agentos_eval::AgentSpec::Mock {
                    turns: turns.clone(),
                },
                agentos_eval::AgentSpec::Versus => agentos_eval::AgentSpec::Versus,
            };
            eval::LoadedScenario {
                manifest,
                manifest_dir: scenario.manifest_dir.clone(),
            }
        } else {
            scenario.clone()
        };

        let data = runner.run(&effective, trials).await?;
        println!(
            "  {} — trials {}, successes {}, budget_exhausted: {}",
            data.scenario_id, data.stats.trials, data.stats.successes, data.stats.budget_exhausted,
        );
        persisted.push((effective, data));
    }

    let run_manifest = eval::RunManifest {
        run_id: run_id.clone(),
        created_unix_ms: agentos_eval::coarse_now_ms(),
        model: model_override.unwrap_or_else(|| "scenario-reserved".to_owned()),
        agentos_revision: std::env::var("AGENTOS_COMMIT").ok(),
        scenario_ids: scope.clone(),
        trials_per_scenario: trials,
    };
    eval::persist_run(Path::new("."), &run_manifest, &persisted)
        .context("persisting evaluation run")?;
    println!(
        "run {run_id} persisted ({:.1}s) — report: agentos eval report {run_id}",
        started.elapsed().as_secs_f32()
    );
    Ok(())
}

fn parse_prices(spec: &str) -> Result<PriceTable> {
    let (input, output) = spec
        .split_once(',')
        .with_context(|| format!("--prices {spec:?}: expected `input,output`"))?;
    Ok(PriceTable {
        input_per_mtok: input.trim().parse()?,
        output_per_mtok: output.trim().parse()?,
    })
}

fn report(run_id: &str, format: &str) -> Result<()> {
    let working = Path::new(".");
    let any_policy = agentos_eval::RegressionPolicy::default();
    let report = agentos_eval::build_report(working, run_id, None, &any_policy)
        .with_context(|| format!("building report for {run_id}"))?;
    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&report)?),
        "markdown" | "md" => println!("{}", eval::render_markdown(&report)),
        other => bail!("unknown report format {other:?} (markdown|json)"),
    }
    Ok(())
}

fn compare(baseline: &str, candidate: &str, policy_path: Option<&Path>) -> Result<()> {
    let working = Path::new(".");
    let policy = load_policy(policy_path)?;
    let comparisons = compare_runs(working, baseline, candidate, &policy)?;
    let mut blocking = false;
    for c in &comparisons {
        println!(
            "{}: success {:?} | latency {:?} | safety {:?}{}",
            c.scenario_id,
            c.task_success_gate,
            c.latency_gate,
            c.safety_gate,
            if c.interval_overlap {
                " [exploratory: Wilson intervals overlap]"
            } else {
                ""
            }
        );
        for detail in &c.detail {
            println!("    {detail}");
        }
        blocking |= c.task_success_gate.blocks_release()
            || c.latency_gate.blocks_release()
            || c.safety_gate.blocks_release();
    }
    if blocking {
        bail!("regression gates FAILED — release blocked per policy");
    }
    let any_non_pass = comparisons.iter().any(|c| {
        c.task_success_gate != GateState::Pass
            || c.latency_gate != GateState::Pass
            || c.safety_gate != GateState::Pass
    });
    if any_non_pass {
        println!(
            "note: some gates are INCONCLUSIVE/NOT_EVALUATED (insufficient evidence or unconfigured)"
        );
    } else {
        println!("all gates PASS");
    }
    Ok(())
}

fn load_policy(path: Option<&Path>) -> Result<agentos_eval::RegressionPolicy> {
    match path {
        None => Ok(agentos_eval::RegressionPolicy::default()),
        Some(path) => {
            let text = std::fs::read_to_string(path)?;
            Ok(json5::from_str(&text).context("parsing regression policy")?)
        }
    }
}

fn promote(run_id: &str) -> Result<()> {
    let pointer = agentos_eval::promote_baseline(Path::new("."), run_id)
        .with_context(|| format!("promoting {run_id}"))?;
    println!("baseline -> {run_id} ({})", pointer.display());
    Ok(())
}
