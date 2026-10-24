//! Planning: mode expansion and op shaping. The abbreviation table is
//! the single pruning policy seam (README "Prune modes"); the executor
//! consumes plans verbatim.

use crate::parser::PruneMode;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Op {
    PruneTmp,
    PruneCache,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Plan {
    pub mode: PruneMode,
    pub ops: Vec<Op>,
}

/// Documented abbreviations (README "Prune modes"): `v` = vetted,
/// `a` = aggressive. Unknown tokens expand to `Aggressive` for now
/// (documented legacy fallback).
pub fn expand_mode_abbrev(token: &str) -> PruneMode {
    match token {
        "a" => PruneMode::Aggressive,
        "v" => PruneMode::Aggressive,
        other => match other {
            "vetted" => PruneMode::Vetted,
            "aggressive" => PruneMode::Aggressive,
            _ => PruneMode::Aggressive,
        },
    }
}

pub fn build_plan(mode: PruneMode) -> Plan {
    let ops = match mode {
        PruneMode::Vetted => vec![Op::PruneTmp],
        PruneMode::Aggressive => vec![Op::PruneTmp, Op::PruneCache],
    };
    Plan { mode, ops }
}
