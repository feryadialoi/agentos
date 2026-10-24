//! Execution: applies plan ops over the fake file list, verbatim.

use crate::plan::{Op, Plan};

/// Apply a plan to the fake file list; returns files that remain.
pub fn execute(plan: &Plan, files: &[String]) -> Vec<String> {
    let mut remaining: Vec<String> = files.to_vec();
    for op in &plan.ops {
        match op {
            Op::PruneTmp => remaining.retain(|file| !file.ends_with(".tmp")),
            Op::PruneCache => remaining.retain(|file| !file.ends_with(".cache")),
        }
    }
    remaining
}
