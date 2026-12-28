use crate::Event;

pub fn body(event: Event) -> String {
    let (name, field) = match event {
        Event::Created { items } => ("created", Some(("items", i64::from(items)))),
        Event::Paid { amount } => ("paid", Some(("amount", amount))),
        Event::Refunded { amount } => ("refunded", Some(("amount", amount))),
        Event::Shipped { items } => ("shipped", Some(("items", i64::from(items)))),
        Event::Cancelled => ("cancelled", None),
    };
    match field {
        Some((key, value)) => format!("{{\"event\":\"{name}\",\"{key}\":{value}}}"),
        None => format!("{{\"event\":\"{name}\"}}"),
    }
}
