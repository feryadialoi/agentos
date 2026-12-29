use crate::{Event, ledger};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Open,
    Paid,
    Shipped,
    PartlyRefunded,
    Refunded,
    Cancelled,
}

pub fn status(events: &[Event]) -> Status {
    let mut status = Status::Open;
    for (at, event) in events.iter().enumerate() {
        status = match event {
            Event::Created { .. } => Status::Open,
            Event::Paid { .. } => Status::Paid,
            Event::Refunded { .. } if ledger::balance(&events[..=at]) <= 0 => Status::Refunded,
            Event::Refunded { .. } => Status::PartlyRefunded,
            Event::Shipped { .. } => Status::Shipped,
            Event::Cancelled => Status::Cancelled,
        };
    }
    status
}
