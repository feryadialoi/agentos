use crate::{Event, money};

pub fn line(event: Event) -> String {
    match event {
        Event::Created { items } => format!("order with {items} items"),
        Event::Paid { amount } => format!("payment of {}", money(amount)),
        Event::Refunded { amount } => format!("refund of {}", money(amount)),
        Event::Shipped { items } => format!("{items} items sent"),
        Event::Cancelled => "order cancelled".into(),
    }
}
