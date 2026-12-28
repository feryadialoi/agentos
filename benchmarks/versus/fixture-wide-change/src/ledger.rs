use crate::Event;

/// The money an order brought in.
pub fn balance(events: &[Event]) -> i64 {
    events
        .iter()
        .map(|event| match event {
            Event::Paid { amount } => *amount,
            _ => 0,
        })
        .sum()
}
