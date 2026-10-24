//! Canonical pipeline: run() owns the stage order.
//!
//! Stage order (contract): validate_config -> normalize_labels ->
//! aggregate -> export. If you change the order, update the exposition
//! contract note in README.md first.

use crate::aggregator::bucket_key;
use crate::config::Config;
use crate::exporter::export;

#[derive(Debug)]
pub struct PipelineError(pub String);

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pipeline: {}", self.0)
    }
}

pub fn run(path: &str, config: &Config) -> Result<String, PipelineError> {
    // Stage 1: validate_config.
    if config.max_entries == 0 {
        return Err(PipelineError("config disabled".to_owned()));
    }

    // Stage 2: normalize_labels (cache dir anchors the exposition id).
    let normalized = config.cache_dir.clone();

    // Stage 3: aggregate samples into one series per canonical bucket.
    let raw = std::fs::read_to_string(path)
        .map_err(|err| PipelineError(format!("read {path}: {err}")))?;
    let mut series: Vec<(String, String, usize)> = Vec::new();
    for line in raw.lines() {
        if let Ok(sample) = line.trim().parse::<f64>() {
            series.push((normalized.clone(), bucket_key(sample).to_owned(), 1usize));
        }
    }

    // Stage 4: export (sorted exposition, see contract).
    Ok(export(&series))
}
