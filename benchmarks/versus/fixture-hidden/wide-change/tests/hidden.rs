use orderflow::status::{Status, status};
use orderflow::{
    Event, audit, email, export, ledger, metrics, permissions, replay, stock, timeline, webhook,
};

const REFUND: Event = Event::Refunded { amount: 1234 };

#[test]
fn every_module_knows_a_refund() {
    assert_eq!(audit::line(REFUND), "refund of 12.34");
    assert_eq!(email::subject(REFUND).as_deref(), Some("Your refund of 12.34"));
    assert_eq!(metrics::counter(REFUND), "orders_refunded");
    assert!(metrics::COUNTERS.contains(&"orders_refunded"), "the dashboard shows it");
    assert_eq!(webhook::body(REFUND), r#"{"event":"refunded","amount":1234}"#);
    assert_eq!(export::row(REFUND).as_deref(), Some("refunded;-12.34"));
    assert_eq!(permissions::needed(REFUND), permissions::Role::Manager);
    assert_eq!(replay::parse("refunded 1234"), Ok(REFUND));
    assert_eq!(timeline::icon(REFUND), "↩");
    assert_eq!(stock::change(REFUND), 0);
}

#[test]
fn money_and_status_follow_refunds() {
    let paid = Event::Paid { amount: 2000 };
    let back = |amount| Event::Refunded { amount };
    assert_eq!(ledger::balance(&[paid, back(500)]), 1500);
    assert_eq!(status(&[paid, back(500)]), Status::PartlyRefunded);
    assert_eq!(status(&[paid, back(2000)]), Status::Refunded);
    assert_eq!(status(&[paid, back(500), back(1500)]), Status::Refunded);
    let shipped = Event::Shipped { items: 1 };
    assert_eq!(status(&[paid, shipped, back(2000)]), Status::Refunded);
}
