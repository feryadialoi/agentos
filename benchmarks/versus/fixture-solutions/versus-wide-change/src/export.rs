use crate::{Event, money};

pub fn row(event: Event) -> Option<String> {
    match event {
        Event::Paid { amount } => Some(format!("paid;{}", money(amount))),
        Event::Refunded { amount } => Some(format!("refunded;{}", money(-amount))),
        _ => None,
    }
}
