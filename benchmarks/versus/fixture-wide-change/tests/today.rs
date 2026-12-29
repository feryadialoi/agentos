use orderflow::{Event, audit, export, ledger, permissions, replay, status, stock};

#[test]
fn an_order_that_goes_well() {
    let events: Vec<Event> = ["created 2", "paid 1234", "shipped 2"]
        .map(|line| replay::parse(line).unwrap())
        .into();
    assert_eq!(status::status(&events), status::Status::Shipped);
    assert_eq!(ledger::balance(&events), 1234);
    assert_eq!(audit::line(events[1]), "payment of 12.34");
    assert_eq!(export::row(events[1]).as_deref(), Some("paid;12.34"));
    assert_eq!(stock::change(events[2]), -2);
}

#[test]
fn only_a_manager_cancels() {
    assert_eq!(permissions::needed(Event::Cancelled), permissions::Role::Manager);
    assert_eq!(permissions::needed(Event::Created { items: 1 }), permissions::Role::Clerk);
}
