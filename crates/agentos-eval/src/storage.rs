//! Result persistence (ADR 0020): one immutable directory per run
//! under `.agentos/eval/runs/<run_id>/`, atomic writes, plain JSON +
//! jsonl artifacts. Completed runs are never rewritten; baseline
//! promotion writes a separate pointer file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::EvalError;
use crate::grader::GradingResult;
use crate::metrics::TrialMetrics;
use crate::runner::ScenarioRunData;
use crate::scenario::{LoadedScenario, ScenarioCategory};

/// Run-level identity manifest (§11: everything needed for compatible
/// comparison, nothing scored).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunManifest {
    pub run_id: String,
    pub created_unix_ms: u64,
    /// Model spec (`provider/model`) or `mock` for offline runs.
    pub model: String,
    /// AgentOS revision (`AGENTOS_COMMIT` env when set; recorded as
    /// `None` otherwise — honestly unknown, not fabricated).
    pub agentos_revision: Option<String>,
    pub scenario_ids: Vec<String>,
    pub trials_per_scenario: u32,
}

/// One scenario's persisted record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioRecord {
    pub scenario_id: String,
    pub category: ScenarioCategory,
    pub trials: Vec<TrialMetrics>,
    /// Deeper grading evidence per trial (order matches `trials`).
    pub grading: Vec<GradingResult>,
}

/// Run storage root: `<dir>/.agentos/eval/runs`.
pub fn runs_root(working_dir: &Path) -> PathBuf {
    working_dir.join(".agentos").join("eval").join("runs")
}

/// Persists a completed evaluation run atomically (staged dir +
/// rename → published runs become immutable).
pub fn persist_run(
    working_dir: &Path,
    manifest: &RunManifest,
    scenarios: &[(LoadedScenario, ScenarioRunData)],
) -> Result<PathBuf, EvalError> {
    if scenarios.is_empty() {
        return Err(EvalError::Comparison(
            "refusing to persist an empty evaluation run (partial evidence must still cover >0 scenarios)"
                .to_owned(),
        ));
    }
    let root = runs_root(working_dir).join(&manifest.run_id);
    let staged = root.with_extension("staging");

    let _ = fs::remove_dir_all(&staged);
    fs::create_dir_all(staged.join("traces")).map_err(|e| EvalError::Persistence {
        path: staged.clone(),
        source: e,
    })?;

    write_json(&staged.join("manifest.json"), manifest)?;
    for (scenario, data) in scenarios {
        let record = ScenarioRecord {
            scenario_id: data.scenario_id.clone(),
            category: scenario.manifest.category.clone(),
            trials: data.trials.iter().map(|t| t.metrics.clone()).collect(),
            grading: data.trials.iter().map(|t| t.grading.clone()).collect(),
        };
        write_json(&staged.join(format!("{}.json", data.scenario_id)), &record)?;

        let trace_path = staged
            .join("traces")
            .join(format!("{}.jsonl", data.scenario_id));
        let writer = fs::File::create(&trace_path).map_err(|e| EvalError::Persistence {
            path: trace_path.clone(),
            source: e,
        })?;
        let mut writer = std::io::BufWriter::new(writer);
        for trial in &data.trials {
            for event in &trial.trace {
                let line = serde_json::to_string(event)
                    .map_err(|e| EvalError::Adapter(format!("trace encode: {e}")))?;
                writeln!(writer, "{line}").map_err(|e| EvalError::Persistence {
                    path: trace_path.clone(),
                    source: e,
                })?;
            }
        }
        writer
            .flush()
            .and_then(|_| writer.get_ref().sync_all())
            .map_err(|e| EvalError::Persistence {
                path: trace_path,
                source: e,
            })?;
    }

    fs::rename(&staged, &root).map_err(|e| EvalError::Persistence {
        path: root.clone(),
        source: e,
    })?;
    Ok(root)
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), EvalError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| EvalError::Adapter(format!("json encode {path:?}: {e}")))?;
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp).map_err(|e| EvalError::Persistence {
        path: tmp.clone(),
        source: e,
    })?;
    file.write_all(text.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|e| EvalError::Persistence {
            path: tmp.clone(),
            source: e,
        })?;
    fs::rename(&tmp, path).map_err(|e| EvalError::Persistence {
        path: tmp,
        source: e,
    })
}

/// A loaded persisted run.
#[derive(Debug, Clone)]
pub struct LoadedRun {
    pub manifest: RunManifest,
    pub scenarios: Vec<ScenarioRecord>,
    pub dir: PathBuf,
}

/// Loads a persisted run directory.
pub fn load_run(working_dir: &Path, run_id: &str) -> Result<LoadedRun, EvalError> {
    let dir = runs_root(working_dir).join(run_id);
    if !dir.is_dir() {
        return Err(EvalError::RunNotFound(run_id.to_owned()));
    }
    let manifest: RunManifest = read_json(&dir.join("manifest.json"))?;
    let mut scenarios = Vec::new();
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| EvalError::Persistence {
            path: dir.clone(),
            source: e,
        })?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|x| x == "json")
                && p.file_name()
                    .is_some_and(|n| n != std::ffi::OsStr::new("manifest.json"))
        })
        .collect();
    entries.sort();
    for path in entries {
        scenarios.push(read_json(&path)?);
    }
    Ok(LoadedRun {
        manifest,
        scenarios,
        dir,
    })
}

/// Baselines are explicit pointer files (promotion is a deliberate
/// action; never auto-replaced, §14).
pub fn baseline_pointer(working_dir: &Path) -> PathBuf {
    working_dir
        .join(".agentos")
        .join("eval")
        .join("baseline.json")
}

pub fn promote_baseline(working_dir: &Path, run_id: &str) -> Result<PathBuf, EvalError> {
    let _ = load_run(working_dir, run_id)?; // must exist
    write_json(&baseline_pointer(working_dir), &run_id)?;
    Ok(baseline_pointer(working_dir))
}

pub fn load_baseline(working_dir: &Path) -> Result<Option<String>, EvalError> {
    let pointer = baseline_pointer(working_dir);
    match pointer.exists() {
        false => Ok(None),
        true => read_json(&pointer).map(Some),
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, EvalError> {
    let text = fs::read_to_string(path).map_err(|e| EvalError::Persistence {
        path: path.to_path_buf(),
        source: e,
    })?;
    serde_json::from_str(&text).map_err(|e| EvalError::Adapter(format!("{path:?}: {e}")))
}
