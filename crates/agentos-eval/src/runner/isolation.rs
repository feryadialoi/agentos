//! Trial workspace isolation (ADR 0018): every trial runs in a fresh
//! temp-directory copy of the fixture, with a pristine copy retained
//! for diff grading. Neither is ever the fixture itself.

use std::path::{Path, PathBuf};

use crate::EvalError;

/// Owns the trial workspace and pristine snapshot; both are deleted on
/// drop (reliable cleanup even on unwind/panic paths).
#[derive(Debug)]
pub struct TrialWorkspace {
    /// The directory the agent works in.
    pub root: PathBuf,
    /// Unmodified fixture copy used only for diff policies.
    pub pristine: PathBuf,
    /// TempDir guards keep the backing dirs alive and delete them on
    /// drop.
    _guard: (tempfile::TempDir, tempfile::TempDir),
}

impl TrialWorkspace {
    /// Copies `fixture` into a fresh trial workspace plus a pristine
    /// snapshot. Fails loudly when the fixture is missing (§21).
    pub fn prepare(scenario_id: &str, fixture: &Path) -> Result<Self, EvalError> {
        if !fixture.is_dir() {
            return Err(EvalError::MissingFixture(fixture.to_path_buf()));
        }
        let trial_dir =
            tempfile::tempdir().map_err(|e| EvalError::Adapter(format!("tempdir: {e}")))?;
        let pristine_dir =
            tempfile::tempdir().map_err(|e| EvalError::Adapter(format!("tempdir: {e}")))?;
        let root = trial_dir.path().join("workspace");
        let pristine = pristine_dir.path().join("pristine");
        copy_dir(fixture, &root)
            .map_err(|e| EvalError::Adapter(format!("fixture copy ({scenario_id}): {e}")))?;
        copy_dir(fixture, &pristine)
            .map_err(|e| EvalError::Adapter(format!("pristine copy ({scenario_id}): {e}")))?;
        Ok(Self {
            root,
            pristine,
            _guard: (trial_dir, pristine_dir),
        })
    }
}

/// Recursively copies `from` into `to` (created).
pub(crate) fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in walkdir::WalkDir::new(from)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
    {
        let rel = entry
            .path()
            .strip_prefix(from)
            .map_err(std::io::Error::other)?;
        let dest = to.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&dest)?;
        } else {
            std::fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}
