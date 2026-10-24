//! Parser-mode contract tests (README "Prune modes").

use grove::{parse, Command, PruneMode};

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn abbreviated_vetted_expands_to_vetted() {
    let command = parse(&argv(&["prune", "--mode=v"])).expect("parsed");
    assert_eq!(command, Command::Prune { mode: PruneMode::Vetted });
}

#[test]
fn abbreviated_aggressive_expands_to_aggressive() {
    let command = parse(&argv(&["prune", "--mode=a"])).expect("parsed");
    assert_eq!(command, Command::Prune { mode: PruneMode::Aggressive });
}

#[test]
fn list_is_recognized() {
    assert_eq!(parse(&argv(&["list"])), Some(Command::List));
}
