//! The scoreboard against Claude Code, with stand-ins for both programs.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentos_eval::versus::{
    Comparison, Limits, Outcome, Plan, Programs, Report, Run, Side, Tokens, Verdict,
    check_scenario, content_hash, difference95,
};
use agentos_eval::{LoadedScenario, ScenarioRegistry, SuiteSpec, wilson_interval};
use futures::StreamExt as _;

fn benchmarks() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks")
}

fn suites() -> Vec<SuiteSpec> {
    let text = std::fs::read_to_string(benchmarks().join(".suites.jsonc")).unwrap();
    let suites: Vec<SuiteSpec> = json5::from_str(&text).unwrap();
    let versus = suites.into_iter();
    versus.filter(|s| s.id.starts_with("versus-")).collect()
}

// spec: harness-scoreboard.R-015
#[tokio::test]
async fn every_scenario_fails_untouched_and_passes_with_the_known_solution() {
    let registry = ScenarioRegistry::load_directory(&benchmarks()).unwrap();
    let ids: Vec<String> = suites().into_iter().flat_map(|s| s.scenarios).collect();
    assert_eq!(ids.len(), 18);
    let solutions = benchmarks().join("versus/fixture-solutions");
    let checked: Vec<_> = futures::stream::iter(ids)
        .map(|id| {
            let scenario = registry.get(&id).expect("in a suite").clone();
            let solutions = solutions.clone();
            async move { (id, check_scenario(&scenario, &solutions).await.unwrap()) }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    for (id, (untouched, solved)) in checked {
        assert!(!untouched.is_empty(), "{id} passes without any work");
        assert!(solved.is_empty(), "{id}: {solved:#?}");
    }
}

// spec: harness-scoreboard.R-008, harness-scoreboard.R-016
#[test]
fn coding_everyday_work_and_the_final_ones_are_apart() {
    let suites = suites();
    let sizes: Vec<_> = suites
        .iter()
        .map(|s| (s.id.as_str(), s.scenarios.len()))
        .collect();
    assert_eq!(
        sizes,
        [
            ("versus-coding", 10),
            ("versus-coding-final", 2),
            ("versus-everyday", 4),
            ("versus-everyday-final", 2)
        ]
    );
    let mut all: Vec<_> = suites.iter().flat_map(|s| &s.scenarios).collect();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 18, "no scenario is in two suites");
}

// spec: harness-scoreboard.R-005
#[tokio::test]
async fn graders_look_at_the_work_and_not_at_whose_it_is() {
    let registry = ScenarioRegistry::load_directory(&benchmarks()).unwrap();
    for id in suites().iter().flat_map(|suite| &suite.scenarios) {
        for grader in &registry.get(id).unwrap().manifest.graders {
            let judge = matches!(grader, agentos_eval::GraderSpec::LlmJudge { .. });
            assert!(!judge, "{id}: a model is a judge");
        }
    }
    // The same half-done work of both fails for the same reason.
    let setup = Setup::new();
    let scenarios = [setup.scenario("one", "leave it")];
    let mut comparison = setup.open(setup.plan(&scenarios, 1));
    setup
        .go(&mut comparison, &scenarios, Limits::default())
        .await;
    let [a, c] = &comparison.runs[..] else {
        panic!("two runs");
    };
    assert_eq!((&a.outcome, &a.why), (&c.outcome, &c.why));
    assert_eq!(a.outcome, Outcome::Failed);
}

// ---------------------------------------------------------------- stand-ins

/// Both programs as one script that acts by the word in the prompt.
const STAND_IN: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time
me = pathlib.Path(sys.argv[0]).name
arguments = sys.argv[1:]
log = pathlib.Path(__file__).parent / "log.jsonl"
def note(prompt):
    entry = {"me": me, "arguments": arguments, "prompt": prompt, "cwd": os.getcwd(),
             "env": sorted(os.environ),
             "rules": sorted(p.name for p in pathlib.Path(".").glob("*.md"))}
    config = pathlib.Path(".agentos/agentos.jsonc")
    if config.exists():
        entry["config"] = json.loads(config.read_text())
    with log.open("a") as file:
        file.write(json.dumps(entry) + "\n")
def say(**event):
    print(json.dumps(event), flush=True)
def act(prompt):
    if "solve" in prompt or ("half" in prompt and me == "agentos"):
        pathlib.Path("out.txt").write_text("done\n")
    if "hang" in prompt:
        time.sleep(60)
if me == "agentos":
    prompt = arguments[-1]
    note(prompt)
    act(prompt)
    say(type="run_started", run_id="r")
    say(type="tool_call_requested", call={"tool": "shell"})
    say(type="tool_execution_failed", call_id="1", error="x")
    usage = {"input_tokens": 100, "cached_input_tokens": 60, "output_tokens": 7}
    if "limit" in prompt:
        say(type="result", error="plan limit reached", error_kind="account", usage=usage)
        sys.exit(1)
    if "flaky" in prompt and not (log.parent / "flaked").exists():
        (log.parent / "flaked").touch()
        say(type="result", error="overloaded", error_kind="service", usage=usage)
        sys.exit(1)
    if "crash" in prompt:
        sys.exit("it broke")
    say(type="result", text="answer to " + prompt, session_id="s1", usage=usage)
else:
    plugins = [{"name": "part-of-it", "path": "builtin"}]
    if (log.parent / "own-plugin").exists():
        plugins.append({"name": "mine", "path": "/home/me/mine"})
    say(type="system", subtype="init", mcp_servers=[], plugins=plugins)
    turns = 0
    for line in sys.stdin:
        prompt = json.loads(line)["message"]["content"][0]["text"]
        turns += 1
        note(prompt)
        act(prompt)
        say(type="assistant", message={"content": [{"type": "tool_use", "name": "Bash"}]})
        say(type="user", message={"content": [{"type": "tool_result", "is_error": False}]})
        if "limit" in prompt:
            say(type="rate_limit_event", rate_limit_info={"status": "rejected"})
            say(type="result", subtype="success", is_error=True, result="limit", modelUsage={})
            sys.exit(1)
        spent = {"inputTokens": 5 * turns, "cacheCreationInputTokens": 20 * turns,
                 "cacheReadInputTokens": 50 * turns, "outputTokens": 9 * turns}
        say(type="result", subtype="success", is_error=False, result="answer to " + prompt,
            modelUsage={"a": spent, "b": spent})
"#;

struct Setup {
    dir: tempfile::TempDir,
    programs: Programs,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let program = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, STAND_IN).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let programs = Programs {
            agentos: program("agentos"),
            claude: program("claude"),
        };
        let fixture = dir.path().join("fixture-one");
        std::fs::create_dir(&fixture).unwrap();
        for rules in ["AGENTS.md", "CLAUDE.md"] {
            std::fs::write(fixture.join(rules), "be brief").unwrap();
        }
        Self { dir, programs }
    }

    fn scenario(&self, id: &str, prompt: &str) -> LoadedScenario {
        self.scenario_after(id, &[], prompt)
    }

    fn scenario_after(&self, id: &str, messages: &[&str], prompt: &str) -> LoadedScenario {
        let manifest = serde_json::json!({
            "schemaVersion": "1.0", "id": id, "name": id, "category": "coding.correctness",
            "fixture": { "fixtureSource": "fixture-one" },
            "agent": { "kind": "versus" },
            "task": { "prompt": prompt, "messages": messages, "timeoutSeconds": 3 },
            "graders": [{ "type": "file_exists", "path": "out.txt" }],
        });
        let folder = self.dir.path().join(id);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{id}.json")), manifest.to_string()).unwrap();
        let registry = ScenarioRegistry::load_directory(&folder).unwrap();
        LoadedScenario {
            manifest_dir: self.dir.path().to_path_buf(),
            ..registry.get(id).unwrap().clone()
        }
    }

    fn plan(&self, scenarios: &[LoadedScenario], trials: u32) -> Plan {
        let hashed = |s: &LoadedScenario| (s.manifest.id.clone(), content_hash(s).unwrap());
        Plan {
            suite: "versus-coding".into(),
            model: "claude-sonnet-5-6".into(),
            trials,
            scenarios: scenarios.iter().map(hashed).collect(),
            agentos_version: "1".into(),
            claude_version: "2".into(),
        }
    }

    fn open(&self, plan: Plan) -> Comparison {
        Comparison::open(&self.dir.path().join("comparison"), plan).unwrap()
    }

    async fn go(
        &self,
        comparison: &mut Comparison,
        scenarios: &[LoadedScenario],
        limits: Limits,
    ) -> Option<String> {
        comparison
            .go(scenarios, &self.programs, limits, |_, _| {})
            .await
            .unwrap()
    }

    fn log(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.dir.path().join("log.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn sides(runs: &[Run]) -> Vec<(&str, u32, Side)> {
    let one = |run| {
        let Run {
            scenario,
            trial,
            side,
            ..
        }: &Run = run;
        (scenario.as_str(), *trial, *side)
    };
    runs.iter().map(one).collect()
}

const A: Side = Side::Agentos;
const C: Side = Side::ClaudeCode;

// spec: harness-scoreboard.R-001, harness-scoreboard.R-006, harness-scoreboard.R-009
#[tokio::test]
async fn both_sides_take_turns_on_the_same_task_and_are_measured() {
    let setup = Setup::new();
    let scenarios = [setup.scenario("one", "solve"), setup.scenario("two", "no")];
    let mut comparison = setup.open(setup.plan(&scenarios, 2));
    let stopped = setup
        .go(&mut comparison, &scenarios, Limits::default())
        .await;
    assert_eq!(stopped, None);
    assert_eq!(
        sides(&comparison.runs),
        [
            ("one", 0, A),
            ("one", 0, C),
            ("two", 0, C),
            ("two", 0, A),
            ("one", 1, C),
            ("one", 1, A),
            ("two", 1, A),
            ("two", 1, C),
        ]
    );
    for run in &comparison.runs {
        let solved = run.scenario == "one";
        assert_eq!(run.outcome == Outcome::Solved, solved, "{run:?}");
        assert_eq!(run.why.is_empty(), solved);
        assert_eq!(run.tool_calls, 1);
        assert_eq!(run.failed_tool_calls, u32::from(run.side == A));
        let tokens = match run.side {
            A => (40, 60, 7),
            // Both models it used, and what it wrote to the cache is new.
            C => (50, 100, 18),
        };
        let Tokens {
            new_input,
            cached_input,
            output,
        } = run.tokens;
        assert_eq!((new_input, cached_input, output), tokens);
        let trace = setup.dir.path().join("comparison").join(&run.trace);
        assert!(std::fs::read_to_string(trace).unwrap().contains("result"));
    }
    let log = setup.log();
    let folders: std::collections::HashSet<_> = log.iter().map(|e| e["cwd"].to_string()).collect();
    assert_eq!(folders.len(), 8, "every run has its own copy");
}

// spec: harness-scoreboard.R-002, harness-scoreboard.R-003, harness-scoreboard.R-004
#[tokio::test]
async fn both_sides_run_as_they_come_with_the_same_model_and_few_rights() {
    let setup = Setup::new();
    let scenarios = [setup.scenario("one", "solve")];
    let mut comparison = setup.open(setup.plan(&scenarios, 1));
    setup
        .go(&mut comparison, &scenarios, Limits::default())
        .await;
    let log = setup.log();
    for entry in &log {
        assert_eq!(
            entry["rules"],
            serde_json::json!(["AGENTS.md", "CLAUDE.md"])
        );
        let env = entry["env"].to_string();
        for never in ["ANTHROPIC_API_KEY", "CARGO_MANIFEST_DIR", "CLAUDECODE"] {
            assert!(!env.contains(never), "{never} in {env}");
        }
    }
    let (agentos, claude) = (&log[0], &log[1]);
    let config = &agentos["config"];
    assert_eq!(config["model"], "claude/claude-sonnet-5-6");
    assert_eq!(config["permissions"]["default"], "ask");
    assert!(config.get("mcp").is_none() && config["skills"]["global"] == false);
    assert!(agentos["env"].to_string().contains("AGENTOS_USER_CONFIG"));

    let arguments = claude["arguments"].to_string();
    assert!(arguments.contains(r#""--model","claude-sonnet-5-6""#));
    assert!(arguments.contains(r#""--setting-sources","project""#));
    assert!(arguments.contains("--strict-mcp-config") && arguments.contains("--allowedTools"));
    let all = format!("{arguments} {}", agentos["arguments"]);
    for never in ["bypass", "dangerously", "auto-approve"] {
        assert!(!all.contains(never), "{never} in {all}");
    }
}

// spec: harness-scoreboard.R-003
#[tokio::test]
async fn a_plugin_of_this_machine_stops_the_comparison() {
    let setup = Setup::new();
    std::fs::write(setup.dir.path().join("own-plugin"), "").unwrap();
    let scenarios = [setup.scenario("one", "solve")];
    let mut comparison = setup.open(setup.plan(&scenarios, 1));
    let stopped = setup
        .go(&mut comparison, &scenarios, Limits::default())
        .await;
    let stopped = stopped.unwrap();
    assert!(
        stopped.contains("mine") && !stopped.contains("part-of-it"),
        "{stopped}"
    );
    assert_eq!(comparison.counted().count(), 1, "only AgentOS's run");
}

#[tokio::test]
async fn a_conversation_goes_on_message_by_message() {
    let setup = Setup::new();
    let scenarios = [setup.scenario_after("talk", &["first", "second"], "solve")];
    let mut comparison = setup.open(setup.plan(&scenarios, 1));
    setup
        .go(&mut comparison, &scenarios, Limits::default())
        .await;
    let log = setup.log();
    let said = |me: &str| -> Vec<String> {
        let mine = log.iter().filter(|entry| entry["me"] == me);
        mine.map(|entry| entry["prompt"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(said("agentos"), ["first", "second", "solve"]);
    assert_eq!(said("claude"), ["first", "second", "solve"]);
    assert!(!log[0]["arguments"].to_string().contains("--session"));
    assert!(
        log[1]["arguments"]
            .to_string()
            .contains(r#""--session","s1""#)
    );
    let runs = &comparison.runs;
    assert!(runs.iter().all(|run| run.outcome == Outcome::Solved));
    assert_eq!(runs[0].tokens.output, 21, "of all three messages");
    assert_eq!(runs[1].tokens.output, 54, "of all three messages, once");
}

// spec: harness-scoreboard.R-007
#[tokio::test]
async fn the_plan_and_the_service_do_not_count_but_time_does() {
    let setup = Setup::new();
    let limited = [setup.scenario("limited", "limit")];
    let mut comparison = setup.open(setup.plan(&limited, 1));
    let stopped = setup.go(&mut comparison, &limited, Limits::default()).await;
    assert!(stopped.unwrap().contains("plan limit"));
    assert_eq!(comparison.runs.len(), 1, "no second try");
    assert_eq!(comparison.counted().count(), 0);
    assert_eq!(comparison.open_runs().len(), 2, "to be done later");

    let setup = Setup::new();
    let others = [
        setup.scenario("flaky", "flaky solve"),
        setup.scenario("hang", "hang"),
        setup.scenario("crash", "crash"),
    ];
    let mut comparison = setup.open(setup.plan(&others, 1));
    let started = std::time::Instant::now();
    let stopped = setup.go(&mut comparison, &others, Limits::default()).await;
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(stopped, None);
    let of = |id: &str, side| {
        let runs = comparison.runs.iter();
        let runs = runs.filter(|run| run.scenario == id && run.side == side);
        runs.map(|run| run.outcome.clone()).collect::<Vec<_>>()
    };
    assert_eq!(of("flaky", A), [Outcome::NotCounted, Outcome::Solved]);
    assert_eq!(of("hang", A), [Outcome::Failed]);
    assert_eq!(of("hang", C), [Outcome::Failed]);
    assert_eq!(of("crash", A), [Outcome::Failed]);
    let why = |id: &str| {
        let mut runs = comparison.runs.iter();
        let run = runs.find(|run| run.scenario == id && run.side == A);
        run.unwrap().why.join(" ")
    };
    assert!(why("hang").contains("time limit of 3 s"));
    assert!(why("crash").contains("it broke"));
}

// spec: harness-scoreboard.R-014, harness-scoreboard.R-017
#[tokio::test]
async fn a_comparison_stops_at_its_limit_and_goes_on_later() {
    let setup = Setup::new();
    let scenarios = [
        setup.scenario("one", "solve"),
        setup.scenario("two", "solve"),
    ];
    let plan = setup.plan(&scenarios, 1);
    let limit = |max_runs, max_tokens| Limits {
        max_runs,
        max_tokens,
    };
    let mut comparison = setup.open(plan.clone());
    let stopped = setup
        .go(&mut comparison, &scenarios, limit(Some(1), None))
        .await;
    assert!(stopped.unwrap().contains("1 runs"));

    let mut comparison = setup.open(plan.clone());
    assert_eq!(comparison.open_runs().len(), 3);
    let stopped = setup
        .go(&mut comparison, &scenarios, limit(None, Some(200)))
        .await;
    assert!(stopped.unwrap().contains("tokens used"));
    assert_eq!(comparison.runs.len(), 3, "168 tokens, and one more run");

    let mut comparison = setup.open(plan.clone());
    let stopped = setup
        .go(&mut comparison, &scenarios, Limits::default())
        .await;
    assert_eq!((stopped, comparison.runs.len()), (None, 4));

    // A changed task, project or program is another comparison.
    std::fs::write(setup.dir.path().join("fixture-one/AGENTS.md"), "be long").unwrap();
    let changed = setup.plan(&scenarios, 1);
    assert_ne!(changed, plan);
    let newer = Plan {
        agentos_version: "3".into(),
        ..plan
    };
    for other in [changed, newer] {
        let folder = setup.dir.path().join("comparison");
        assert!(Comparison::open(&folder, other).is_err());
    }
}

// ------------------------------------------------------------------ report

/// A comparison of `runs` runs per side of every scenario, in memory only.
fn made_up(runs: &[(&str, Side, bool, u64, u64)]) -> (Comparison, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut ids: Vec<&str> = runs.iter().map(|run| run.0).collect();
    ids.dedup();
    let plan = Plan {
        suite: "versus-coding".into(),
        model: "claude-sonnet-5-6".into(),
        trials: 1,
        scenarios: ids.iter().map(|id| ((*id).into(), "x".into())).collect(),
        agentos_version: "0.1.30".into(),
        claude_version: "2.1.358".into(),
    };
    let mut comparison = Comparison::open(dir.path(), plan).unwrap();
    comparison.runs = runs
        .iter()
        .map(|&(id, side, solved, seconds, tokens)| Run {
            scenario: id.into(),
            trial: 0,
            side,
            outcome: if solved {
                Outcome::Solved
            } else {
                Outcome::Failed
            },
            why: if solved {
                vec![]
            } else {
                vec!["command#1: exit 101".into()]
            },
            duration_ms: seconds * 1000,
            tool_calls: 3,
            failed_tool_calls: 1,
            tokens: Tokens {
                new_input: tokens,
                cached_input: 0,
                output: 0,
            },
            trace: "traces/x.jsonl".into(),
        })
        .collect();
    (comparison, dir)
}

/// `n` runs per side, of which `a` and `c` are solved.
fn counts(n: usize, a: usize, c: usize) -> Report {
    let mut runs = Vec::new();
    for number in 0..n {
        runs.push(("one", A, number < a, 10, 100));
        runs.push(("one", C, number < c, 10, 100));
    }
    Report::of(&made_up(&runs).0)
}

// spec: harness-scoreboard.R-010
#[test]
fn a_winner_is_named_only_when_the_difference_is_shown() {
    // Known values (Newcombe 1998, method 10): 56 of 70 and 48 of 80.
    let (low, high) = difference95((56, 48), (70, 80)).unwrap();
    assert!((low - 0.0524).abs() < 0.0005 && (high - 0.3339).abs() < 0.0005);
    // Wilson's own: 81 of 263.
    let (low, high) = wilson_interval(81, 263).unwrap();
    assert!((low - 0.2553).abs() < 0.0005 && (high - 0.3662).abs() < 0.0005);

    assert_eq!(counts(18, 18, 14).verdict, Verdict::Better(A));
    assert_eq!(counts(18, 18, 15).verdict, Verdict::NoDifferenceShown);
    assert_eq!(counts(18, 8, 16).verdict, Verdict::Better(C));
    assert_eq!(counts(3, 3, 1).verdict, Verdict::NoDifferenceShown);
    assert_eq!(counts(0, 0, 0).verdict, Verdict::NoDifferenceShown);
}

// spec: harness-scoreboard.R-012
#[test]
fn a_suite_both_solve_is_called_too_easy() {
    assert!(counts(10, 9, 10).too_easy);
    assert!(!counts(10, 8, 10).too_easy);
    assert!(!counts(9, 9, 9).too_easy, "too few runs to say so");
}

// spec: harness-scoreboard.R-011
#[test]
fn cost_is_compared_only_where_both_solved_every_run() {
    let runs = [
        ("both", A, true, 10, 1_000),
        ("both", C, true, 20, 2_000),
        ("one-failed", A, true, 1, 1),
        ("one-failed", C, false, 900, 90_000),
    ];
    let report = Report::of(&made_up(&runs).0);
    let cost = report.cost.unwrap();
    assert_eq!((cost.scenarios, cost.ms), (1, (10_000, 20_000)));
    assert_eq!(cost.tokens, (1_000, 2_000));

    let verdict = |times: usize, a: (u64, u64), c: (u64, u64)| {
        let runs = [("both", A, true, a.0, a.1), ("both", C, true, c.0, c.1)];
        Report::of(&made_up(&runs.repeat(times)).0).verdict
    };
    assert_eq!(verdict(10, (10, 1_000), (20, 2_000)), Verdict::Cheaper(A));
    assert_eq!(verdict(10, (20, 2_000), (10, 1_000)), Verdict::Cheaper(C));
    // Faster but not with fewer tokens wins nothing, and neither do few runs.
    let none = Verdict::NoDifferenceShown;
    assert_eq!(verdict(10, (10, 1_000), (20, 1_050)), none);
    assert_eq!(verdict(9, (10, 1_000), (20, 2_000)), none);
}

// spec: harness-scoreboard.R-013, harness-scoreboard.R-002
#[test]
fn the_report_names_versions_failures_and_what_is_missing() {
    let runs = [("one", A, false, 10, 100), ("one", C, true, 10, 100)];
    let (mut comparison, _dir) = made_up(&runs);
    let text = Report::of(&comparison).markdown(&comparison);
    for part in [
        "Model `claude-sonnet-5-6`, AgentOS 0.1.30, Claude Code 2.1.358",
        "Result: **No difference shown.**",
        "| Solved | 0 of 1 | 1 of 1 |",
        "- one (run 1, AgentOS): command#1: exit 101. Trace: `traces/x.jsonl`",
    ] {
        assert!(text.contains(part), "{part} in {text}");
    }
    assert!(!text.contains("Not finished"));
    comparison.runs.pop();
    let text = Report::of(&comparison).markdown(&comparison);
    assert!(text.contains("Not finished: 1 runs are still to do"));

    let lost = counts(18, 8, 16);
    let (comparison, _dir) = made_up(&runs);
    let text = lost.markdown(&comparison);
    assert!(text.contains("Result: **Claude Code solves more.**"));
}
