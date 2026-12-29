use crate::{Event, money};

/// The subject of the mail to the customer. `None` sends none.
pub fn subject(event: Event) -> Option<String> {
    match event {
        Event::Paid { amount } => Some(format!("We received {}", money(amount))),
        Event::Shipped { .. } => Some("Your order is on its way".into()),
        Event::Cancelled => Some("Your order was cancelled".into()),
        // Nothing to say about the others.
        _ => None,
    }
}
