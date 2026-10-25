//! Scenario registry: load manifests from a directory tree, dedupe
//! ids, deterministic ordering (ADR 0019).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::EvalError;

use super::manifest::{LoadedScenario, ScenarioCategory, ScenarioManifest, load_manifest};

/// Loads and owns validated scenarios.
#[derive(Debug, Default)]
pub struct ScenarioRegistry {
    /// Ordered by id (BTreeMap) so enumeration is reproducible.
    scenarios: BTreeMap<String, LoadedScenario>,
}

/// Suite index metadata: which scenarios belong to a named suite.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SuiteSpec {
    pub id: String,
    pub scenarios: Vec<String>,
}

impl ScenarioRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.scenarios.len()
    }

    pub fn is_empty(&self) -> bool {
        self.scenarios.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&LoadedScenario> {
        self.scenarios.get(id)
    }

    /// All scenario ids in stable order.
    pub fn ids(&self) -> Vec<&str> {
        self.scenarios.keys().map(String::as_str).collect()
    }

    pub fn ids_of_category(&self, category: &ScenarioCategory) -> Vec<&str> {
        self.scenarios
            .values()
            .filter(|s| s.manifest.category == *category)
            .map(|s| s.manifest.id.as_str())
            .collect()
    }

    pub fn insert(&mut self, loaded: LoadedScenario) -> Result<(), EvalError> {
        let id = loaded.manifest.id.clone();
        match self.scenarios.get(&id) {
            Some(existing) => Err(EvalError::DuplicateScenario(
                id,
                existing.manifest_dir.clone(),
                loaded.manifest_dir.clone(),
            )),
            None => {
                self.scenarios.insert(id, loaded);
                Ok(())
            }
        }
    }

    /// Loads every `*.jsonc`/`*.json` manifest under a root directory
    /// (recursive), validating each. Halts on the first invalid
    /// manifest with its path + problem.
    pub fn load_directory(root: &Path) -> Result<Self, EvalError> {
        let mut registry = Self::new();
        let mut files: Vec<PathBuf> = walkdir::WalkDir::new(root)
            .sort_by_file_name()
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .filter(|p| {
                matches!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("jsonc") | Some("json")
                ) && !p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                    // Dotfiles (.suites.jsonc) and policies are
                    // not scenarios.
                    name.starts_with('.') || name.starts_with("regression-")
                })
            })
            // Fixture workspace copies (their own agentos.jsonc) are not
            // scenario manifests.
            .filter(|p| {
                !p.iter()
                    .any(|segment| segment.to_str().is_some_and(|s| s.starts_with("fixture-")))
            })
            .collect();
        files.sort();
        for path in files {
            let manifest = load_manifest(&path)?;
            registry.insert(LoadedScenario {
                manifest,
                manifest_dir: path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from(".")),
            })?;
        }
        Ok(registry)
    }

    /// Loads a suite spec and resolves ids against this registry.
    pub fn resolve_suite(&self, suite: &SuiteSpec) -> Result<Vec<&LoadedScenario>, EvalError> {
        suite
            .scenarios
            .iter()
            .map(|id| {
                self.get(id)
                    .ok_or_else(|| EvalError::Comparison(format!("unknown scenario {id:?}")))
            })
            .collect()
    }

    /// Reference access to one validated manifest.
    pub fn manifest(&self, id: &str) -> Result<&ScenarioManifest, EvalError> {
        self.get(id)
            .map(|s| &s.manifest)
            .ok_or_else(|| EvalError::Comparison(format!("unknown scenario {id:?}")))
    }
}
