/// Something that happened to an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Created { items: u32 },
    Paid { amount: i64 },
    Refunded { amount: i64 },
    Shipped { items: u32 },
    Cancelled,
}
