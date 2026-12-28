use crate::Event;

pub fn balance(events: &[Event]) -> i64 {
    events
        .iter()
        .map(|event| match event {
            Event::Paid { amount } => *amount,
            Event::Refunded { amount } => -*amount,
            _ => 0,
        })
        .sum()
}
