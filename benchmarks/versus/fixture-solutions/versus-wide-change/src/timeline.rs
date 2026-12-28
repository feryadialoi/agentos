use crate::Event;

pub fn icon(event: Event) -> &'static str {
    match event {
        Event::Paid { .. } => "€",
        Event::Refunded { .. } => "↩",
        Event::Shipped { .. } => "→",
        Event::Cancelled => "×",
        _ => "•",
    }
}
