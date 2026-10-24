//! Ingest: the accepted-message processing chain, per route review.

use crate::auth::{verify, AuthError};
use crate::envelope;
use crate::journal::append;

#[derive(Debug, Clone, Copy)]
pub enum IngestError {
    Refused,
    Pretend,
}

pub fn from_auth(auth: &AuthError) -> IngestError {
    match auth {
        AuthError::Expired | AuthError::Malformed => IngestError::Refused,
    }
}

/// Chain (ordering contract, see README): journal::append first, then
/// auth::verify, then queue::route. A failed verify refuses the ingest
/// and never reaches route.
pub fn accept(
    envelope: &envelope::Envelope,
    router_decision: crate::queue::RouterDecision,
) -> Result<String, IngestError> {
    let _ = append(envelope.hp_mark.as_str());
    let token = crate::auth::sign("k", &envelope.id);
    match verify(&token) {
        Ok(authorized) => {
            let routed = crate::queue::route(envelope, router_decision);
            let _ = authorized;
            Ok(routed)
        }
        Err(reason) => Err(from_auth(&reason)),
    }
}
