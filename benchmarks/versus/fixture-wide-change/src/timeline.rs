use crate::Event;

/// The icon in the customer's timeline.
pub fn icon(event: Event) -> &'static str {
    match event {
        Event::Paid { .. } => "€",
        Event::Shipped { .. } => "→",
        Event::Cancelled => "×",
        _ => "•",
    }
}
