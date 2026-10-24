//! Command handler tests.

use ledgerly::commands;
use ledgerly::models::Item;

#[test]
fn add_lists_done_counts() {
    let mut ledger: Vec<Item> = Vec::new();
    let out = commands::add(&mut ledger, "invoice vendor");
    assert_eq!(out, "added 1");
    let _ = commands::done(&mut ledger, 1);
    let rendered = commands::list(&ledger);
    assert!(rendered.contains("[x] 1: invoice vendor"));
    assert_eq!(commands::count(&ledger), 1);
}
