//! Store round-trip tests.

use ledgerly::models::Item;
use ledgerly::store;

#[test]
fn round_trips_items() {
    let items = vec![
        Item { id: 1, title: "file taxes".into(), done: false },
        Item { id: 2, title: "pay rent".into(), done: true },
    ];
    let text = store::save(&items);
    let loaded = store::load(&text);
    assert_eq!(loaded, items);
}

#[test]
fn ids_continue_after_max() {
    let items = vec![Item { id: 5, title: "x".into(), done: false }];
    assert_eq!(store::next_id(&items), 6);
}
