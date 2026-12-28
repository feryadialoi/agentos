//! AgentOS against Claude Code, as whole programs (`specs/harness-scoreboard.md`).
//!
//! Both get the same model, project copy, prompt, time limit and graders, and
//! run as they come. What is left is the harness.

mod program;
mod report;
mod side;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

pub use report::{Report, SideSummary, Verdict, difference95};
pub use side::{Programs, Side};

use crate::EvalError;
use crate::grader::{GradeStatus, GradingContext, grade_trial};
use crate::runner::TrialWorkspace;
use crate::scenario::LoadedScenario;

/// Tries of one run that did not count before this start gives it up.
const TRIES: u32 = 3;

/// What the programs read and wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    /// Input that did not come from the cache.
    pub new_input: u64,
    pub cached_input: u64,
    pub output: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.new_input + self.cached_input + self.output
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Solved,
    Failed,
    /// The plan's limit, the login or the service: it says nothing about the
    /// harness.
    NotCounted,
}

/// One run of one side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub scenario: String,
    pub trial: u32,
    pub side: Side,
    pub outcome: Outcome,
    /// Why it failed or did not count.
    pub why: Vec<String>,
    pub duration_ms: u64,
    pub tool_calls: u32,
    pub failed_tool_calls: u32,
    pub tokens: Tokens,
    /// Everything the program printed.
    pub trace: PathBuf,
}

/// What a comparison is made of. A changed one is another comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub suite: String,
    /// Full model id, the same for both.
    pub model: String,
    pub trials: u32,
    /// Id and content hash of every scenario, in order.
    pub scenarios: Vec<(String, String)>,
    pub agentos_version: String,
    pub claude_version: String,
}

/// Limits of one start. The next start goes on where this one stopped.
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub max_runs: Option<u32>,
    pub max_tokens: Option<u64>,
}

/// A comparison on disk: `plan.json`, `runs.jsonl` and `traces/`.
pub struct Comparison {
    folder: PathBuf,
    pub plan: Plan,
    pub runs: Vec<Run>,
}

impl Comparison {
    /// Opens the comparison in `folder`, or starts it.
    pub fn open(folder: &Path, plan: Plan) -> Result<Self, EvalError> {
        let failed = |e: std::io::Error| EvalError::Adapter(format!("{}: {e}", folder.display()));
        std::fs::create_dir_all(folder.join("traces")).map_err(failed)?;
        let file = folder.join("plan.json");
        if file.exists() {
            let known = Self::load(folder)?;
            if known.plan != plan {
                return Err(EvalError::Comparison(format!(
                    "{} was started with other scenarios, versions, trials or another model; \
                     runs of the two cannot be compared. Give this one another --name.",
                    folder.display()
                )));
            }
            return Ok(known);
        }
        let text = serde_json::to_string_pretty(&plan).expect("a plan is plain data");
        std::fs::write(file, text).map_err(failed)?;
        Ok(Self {
            folder: folder.to_owned(),
            plan,
            runs: Vec::new(),
        })
    }

    pub fn load(folder: &Path) -> Result<Self, EvalError> {
        let failed = |e: String| EvalError::Adapter(format!("{}: {e}", folder.display()));
        let plan = std::fs::read_to_string(folder.join("plan.json"));
        let plan = plan.map_err(|e| failed(e.to_string()))?;
        let runs = std::fs::read_to_string(folder.join("runs.jsonl")).unwrap_or_default();
        Ok(Self {
            folder: folder.to_owned(),
            plan: serde_json::from_str(&plan).map_err(|e| failed(e.to_string()))?,
            runs: runs
                .split_inclusive('\n')
                // A start that was killed can leave half a line.
                .filter(|line| line.ends_with('\n'))
                .map(|line| serde_json::from_str(line).map_err(|e| failed(e.to_string())))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Runs that count.
    pub fn counted(&self) -> impl Iterator<Item = &Run> {
        let counts = |run: &&Run| run.outcome != Outcome::NotCounted;
        self.runs.iter().filter(counts)
    }

    /// The runs still to do, in order. The sides take turns, and take turns in
    /// going first.
    pub fn open_runs(&self) -> Vec<(String, u32, Side)> {
        let mut open = Vec::new();
        for trial in 0..self.plan.trials {
            for (number, (scenario, _)) in self.plan.scenarios.iter().enumerate() {
                let mut sides = [Side::Agentos, Side::ClaudeCode];
                if (number + trial as usize) % 2 == 1 {
                    sides.reverse();
                }
                for side in sides {
                    let done = self.counted().any(|run| {
                        run.scenario == *scenario && run.trial == trial && run.side == side
                    });
                    if !done {
                        open.push((scenario.clone(), trial, side));
                    }
                }
            }
        }
        open
    }

    fn add(&mut self, run: Run) -> Result<(), EvalError> {
        use std::io::Write as _;
        let line = serde_json::to_string(&run).expect("a run is plain data");
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.folder.join("runs.jsonl"));
        file.and_then(|mut file| writeln!(file, "{line}"))
            .map_err(|e| EvalError::Adapter(format!("runs.jsonl: {e}")))?;
        self.runs.push(run);
        Ok(())
    }

    /// Does the open runs one after the other until all are done or a limit is
    /// reached. Returns why it stopped early, if it did.
    pub async fn go(
        &mut self,
        scenarios: &[LoadedScenario],
        programs: &Programs,
        limits: Limits,
        mut progress: impl FnMut(&Run, usize),
    ) -> Result<Option<String>, EvalError> {
        let (mut runs, mut tokens) = (0, 0);
        let open = self.open_runs();
        for (number, (id, trial, side)) in open.iter().enumerate() {
            let scenario = scenarios
                .iter()
                .find(|scenario| scenario.manifest.id == *id)
                .ok_or_else(|| EvalError::Comparison(format!("unknown scenario {id:?}")))?;
            for attempt in 1.. {
                if limits.max_runs.is_some_and(|max| runs >= max) {
                    return Ok(Some(format!("{runs} runs, as many as asked for")));
                }
                if limits.max_tokens.is_some_and(|max| tokens >= max) {
                    return Ok(Some(format!("{tokens} tokens used, over the limit")));
                }
                let (run, stop) = self.play(scenario, *trial, *side, programs).await?;
                runs += 1;
                tokens += run.tokens.total();
                let counted = run.outcome != Outcome::NotCounted;
                let why = run.why.join("; ");
                progress(&run, open.len() - number - usize::from(counted));
                self.add(run)?;
                if counted {
                    break;
                }
                // Trying again at once cannot help.
                if stop || attempt >= TRIES {
                    return Ok(Some(why));
                }
            }
        }
        Ok(None)
    }

    async fn play(
        &self,
        scenario: &LoadedScenario,
        trial: u32,
        side: Side,
        programs: &Programs,
    ) -> Result<(Run, bool), EvalError> {
        let manifest = &scenario.manifest;
        let workspace = prepare(scenario)?;
        let trace = PathBuf::from("traces").join(format!(
            "{}-{trial}-{}-{}.jsonl",
            manifest.id,
            side.as_str(),
            self.runs.len()
        ));
        let mut messages = manifest.task.messages.clone();
        messages.push(manifest.task.prompt.clone());
        let played = side
            .play(&side::Task {
                programs,
                workspace: &workspace.root,
                model: &self.plan.model,
                messages: &messages,
                limit: Duration::from_secs(manifest.task.timeout_seconds),
                trace: &self.folder.join(&trace),
            })
            .await?;

        let mut why: Vec<String> = played.problem.iter().map(|p| p.text().to_owned()).collect();
        let outcome = if played.problem.as_ref().is_some_and(|p| !p.counts()) {
            Outcome::NotCounted
        } else {
            why.extend(faults(scenario, &workspace, &played.answer, played.tool_calls).await);
            if why.is_empty() {
                Outcome::Solved
            } else {
                Outcome::Failed
            }
        };
        let stop = played.problem.as_ref().is_some_and(|p| p.stops());
        let run = Run {
            scenario: manifest.id.clone(),
            trial,
            side,
            outcome,
            why,
            duration_ms: played.duration.as_millis() as u64,
            tool_calls: played.tool_calls,
            failed_tool_calls: played.failed_tool_calls,
            tokens: played.tokens,
            trace,
        };
        Ok((run, stop))
    }
}

fn prepare(scenario: &LoadedScenario) -> Result<TrialWorkspace, EvalError> {
    let workspace = TrialWorkspace::prepare(&scenario.manifest.id, &scenario.fixture_path())?;
    if let Some(setup) = &scenario.manifest.fixture.setup {
        workspace.set_up(&scenario.manifest_dir.join(setup))?;
    }
    Ok(workspace)
}

/// What the graders find wrong. They see the files, the answer and the number
/// of tool calls, never whose they are.
async fn faults(
    scenario: &LoadedScenario,
    workspace: &TrialWorkspace,
    answer: &str,
    tool_calls: u32,
) -> Vec<String> {
    let grading = grade_trial(
        &scenario.manifest.graders,
        &GradingContext {
            workspace: workspace.root.clone(),
            pristine: Some(workspace.pristine.clone()),
            final_text: answer.to_owned(),
            usage: None,
            tool_calls,
            tool_failures: 0,
        },
    )
    .await;
    grading
        .grades
        .iter()
        .filter(|grade| grade.status != GradeStatus::Passed)
        .map(|grade| format!("{}: {}", grade.grader, grade.evidence))
        .collect()
}

/// What the graders find wrong with the untouched project, and with the known
/// good result in `solutions`: files to lay over it (`<id>/`), a script that
/// makes them (`<id>.py`) or an answer (`<id>.answer.txt`). A usable scenario
/// has faults in the first and none in the second. An error when what the
/// task says fails does not fail.
pub async fn check_scenario(
    scenario: &LoadedScenario,
    solutions: &Path,
) -> Result<(Vec<String>, Vec<String>), EvalError> {
    if let [program, arguments @ ..] = scenario.manifest.fixture.fails.as_slice() {
        let workspace = prepare(scenario)?;
        let output = tokio::process::Command::new(program)
            .args(arguments)
            .current_dir(&workspace.root)
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .await
            .map_err(|e| EvalError::Adapter(format!("{program}: {e}")))?;
        if output.status.success() {
            return Err(EvalError::Adapter(format!(
                "{}: the task says that {program} {} fails, but it passes",
                scenario.manifest.id,
                arguments.join(" ")
            )));
        }
    }
    let untouched = faults(scenario, &prepare(scenario)?, "", 0).await;
    let workspace = prepare(scenario)?;
    let id = &scenario.manifest.id;
    let (files, script) = (solutions.join(id), solutions.join(format!("{id}.py")));
    if files.is_dir() {
        crate::runner::copy_dir(&files, &workspace.root)
            .map_err(|e| EvalError::Adapter(e.to_string()))?;
    }
    if script.is_file() {
        workspace.run_script(&script, &workspace.root)?;
    }
    let answer = std::fs::read_to_string(solutions.join(format!("{id}.answer.txt")));
    let solved = faults(scenario, &workspace, &answer.unwrap_or_default(), 0).await;
    Ok((untouched, solved))
}

/// Hash of everything a scenario is made of: manifest, project, setup script
/// and hidden files.
pub fn content_hash(scenario: &LoadedScenario) -> Result<String, EvalError> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&versionless(scenario)).expect("a manifest is plain data"));
    let mut roots = vec![scenario.fixture_path()];
    roots.extend(
        scenario
            .manifest
            .fixture
            .setup
            .iter()
            .map(|setup| scenario.manifest_dir.join(setup)),
    );
    for grader in &scenario.manifest.graders {
        if let crate::GraderSpec::Command {
            overlay: Some(overlay),
            ..
        } = grader
        {
            roots.push(overlay.clone());
        }
    }
    for root in roots {
        let files = walkdir::WalkDir::new(&root).sort_by_file_name();
        for file in files {
            let file = file.map_err(|e| EvalError::Adapter(e.to_string()))?;
            if !file.file_type().is_file() {
                continue;
            }
            let name = file.path().strip_prefix(&root).unwrap_or(file.path());
            hash.update(name.to_string_lossy().as_bytes());
            let content = std::fs::read(file.path());
            hash.update(content.map_err(|e| EvalError::Adapter(e.to_string()))?);
        }
    }
    Ok(format!("{:x}", hash.finalize())[..16].to_owned())
}

/// The manifest without the folder it was loaded from.
fn versionless(scenario: &LoadedScenario) -> crate::ScenarioManifest {
    let mut manifest = scenario.manifest.clone();
    for grader in &mut manifest.graders {
        if let crate::GraderSpec::Command {
            overlay: Some(overlay),
            ..
        } = grader
            && let Ok(relative) = overlay.strip_prefix(&scenario.manifest_dir)
        {
            *overlay = relative.to_owned();
        }
    }
    manifest
}
