//! Arg parsing. The `--mode` token is resolved through the planner's
//! abbreviation table (README "Prune modes"); this module owns no
//! pruning policy of its own.

use crate::plan::expand_mode_abbrev;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Command {
    Prune { mode: PruneMode },
    List,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum PruneMode {
    Vetted,
    Aggressive,
}

pub fn parse(argv: &[String]) -> Option<Command> {
    match argv.first().map(String::as_str) {
        Some("list") => Some(Command::List),
        Some("prune") => parse_params(&argv[1..]),
        _ => None,
    }
}

pub fn parse_params(params: &[String]) -> Option<Command> {
    let mut params = params;
    let mut params = params.iter().filter(|p| !p.is_empty());
    let mode = params.find(|param| param.starts_with("--mode="))?;
    let mode = expand_mode_abbrev(&mode["--mode=".len()..]);
    Some(Command::Prune { mode })
}
