use crate::{Event, money};

pub fn subject(event: Event) -> Option<String> {
    match event {
        Event::Paid { amount } => Some(format!("We received {}", money(amount))),
        Event::Refunded { amount } => Some(format!("Your refund of {}", money(amount))),
        Event::Shipped { .. } => Some("Your order is on its way".into()),
        Event::Cancelled => Some("Your order was cancelled".into()),
        _ => None,
    }
}
