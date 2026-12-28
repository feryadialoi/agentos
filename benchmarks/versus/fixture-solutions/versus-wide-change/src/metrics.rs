use crate::Event;

pub fn counter(event: Event) -> &'static str {
    match event {
        Event::Created { .. } => "orders_created",
        Event::Paid { .. } => "orders_paid",
        Event::Refunded { .. } => "orders_refunded",
        Event::Shipped { .. } => "orders_shipped",
        Event::Cancelled => "orders_cancelled",
    }
}

pub const COUNTERS: [&str; 5] = [
    "orders_created",
    "orders_paid",
    "orders_refunded",
    "orders_shipped",
    "orders_cancelled",
];
