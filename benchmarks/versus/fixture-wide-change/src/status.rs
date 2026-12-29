use crate::Event;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Open,
    Paid,
    Shipped,
    Cancelled,
}

/// Where an order stands after these events.
pub fn status(events: &[Event]) -> Status {
    let mut status = Status::Open;
    for event in events {
        status = match event {
            Event::Created { .. } => Status::Open,
            Event::Paid { .. } => Status::Paid,
            Event::Shipped { .. } => Status::Shipped,
            Event::Cancelled => Status::Cancelled,
        };
    }
    status
}
