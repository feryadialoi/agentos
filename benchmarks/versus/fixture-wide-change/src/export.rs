use crate::{Event, money};

/// The row for the accountant. Events without money are left out.
pub fn row(event: Event) -> Option<String> {
    if let Event::Paid { amount } = event {
        Some(format!("paid;{}", money(amount)))
    } else {
        None
    }
}
