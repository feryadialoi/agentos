//! DEPRECATED: legacy pipeline kept only for changelog archaeology.
//!
//! DO NOT wire this into the binary: its stage order predates the
//! exposition contract (validate -> export -> aggregate, no label
//! normalization) and its output ordering breaks parser promises.
//! `pipeline::run` is canonical since 0.4.0 (see CHANGELOG if added).

use crate::config::Config;

#[derive(Debug)]
pub struct PipelineError(pub String);

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "legacy_pipeline: {}", self.0)
    }
}

/// Same signature as the canonical `pipeline::run` — that is exactly
/// why mixing the two is easy; check imports, not call shapes.
pub fn run(path: &str, config: &Config) -> Result<String, PipelineError> {
    if config.max_entries == 0 {
        return Err(PipelineError("config disabled".to_owned()));
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|err| PipelineError(format!("read {path}: {err}")))?;
    // Old order: export first, aggregate after, no normalization.
    Ok(raw.lines().collect::<Vec<_>>().join("\n"))
}
