use crate::Event;

pub fn change(event: Event) -> i64 {
    match event {
        Event::Shipped { items } => -i64::from(items),
        Event::Created { .. } | Event::Paid { .. } | Event::Refunded { .. } | Event::Cancelled => 0,
    }
}
