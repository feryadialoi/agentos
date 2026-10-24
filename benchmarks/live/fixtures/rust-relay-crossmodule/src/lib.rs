//! relay: token verification, envelope routing, dead-letter parking.

pub mod auth;
pub mod dlq;
pub mod envelope;
pub mod ingest;
pub mod journal;
pub mod queue;

pub use auth::{sign, verify, AuthError, Token};
