use crate::Event;

/// How many items leave the shelf.
pub fn change(event: Event) -> i64 {
    match event {
        Event::Shipped { items } => -i64::from(items),
        Event::Created { .. } | Event::Paid { .. } | Event::Cancelled => 0,
    }
}
