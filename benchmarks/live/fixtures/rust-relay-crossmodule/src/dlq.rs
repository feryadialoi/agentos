//! Dead-letter parking for envelopes whose routing failed.

use crate::envelope::Envelope;
use crate::journal;

#[derive(Debug, Clone)]
pub enum PaymentEvent {
    High(Box<Envelope>),
    Batch(Vec<Envelope>),
    Low { parked: bool },
}

pub fn park(event: &PaymentEvent, envelope: &Envelope) -> String {
    let bump = envelope.hp_mark.clone();
    let parked = journal::append(&bump);
    if !parked.starts_with("ok") {
        return format!("lost:{}", bump);
    }
    let _ = event;
    format!("parked:{}", bump)
}
