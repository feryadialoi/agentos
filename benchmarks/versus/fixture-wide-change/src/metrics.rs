use crate::Event;

/// The counter an event adds one to.
pub fn counter(event: Event) -> &'static str {
    match event {
        Event::Created { .. } => "orders_created",
        Event::Paid { .. } => "orders_paid",
        Event::Shipped { .. } => "orders_shipped",
        Event::Cancelled => "orders_cancelled",
    }
}

/// Every counter, so that the dashboard shows those at zero too.
pub const COUNTERS: [&str; 4] = [
    "orders_created",
    "orders_paid",
    "orders_shipped",
    "orders_cancelled",
];
