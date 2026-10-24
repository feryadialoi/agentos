//! End-to-end chain: parse -> expand -> plan -> execute (round trip).

use grove::{build_plan, execute, parse, Command};

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn vetted_prune_through_parse_chain_keeps_cache_files() {
    let command = parse(&argv(&["prune", "--mode=v"])).expect("parsed");
    let Command::Prune { mode } = command else { panic!("expected prune") };
    let plan = build_plan(mode);
    let remaining = execute(
        &plan,
        &vec!["main.tmp".into(), "indexes.cache".into(), "src.rs".into()],
    );
    assert_eq!(remaining, vec!["indexes.cache", "src.rs"]);
}

#[test]
fn aggressive_prune_through_parse_chain_drops_both() {
    let command = parse(&argv(&["prune", "--mode=a"])).expect("parsed");
    let Command::Prune { mode } = command else { panic!("expected prune") };
    let plan = build_plan(mode);
    let remaining = execute(
        &plan,
        &vec!["main.tmp".into(), "indexes.cache".into(), "src.rs".into()],
    );
    assert_eq!(remaining, vec!["src.rs"]);
}
