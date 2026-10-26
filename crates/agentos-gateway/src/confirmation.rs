//! Expiring, single-use confirmation tokens (0035 §4 workflow start,
//! §10 approvals). The registry is provider-neutral: adapters mint
//! opaque tokens, the core guarantees expiry + single use. Secrets are
//! never stored inside tokens — the token is a random reference to
//! this in-memory (later: durable) registry entry.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rand::RngCore;

/// A held confirmation: what will run, for whom it was minted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiringConfirmation {
    pub token: String,
    /// Serialized operational payload (opaque to the adapter).
    pub payload: String,
    /// Binding key of the principal the token was minted for; only
    /// that principal may consume it.
    pub owner_key: String,
    pub expires_at: SystemTime,
}

/// In-memory registry for v0.13 phase 1. Durable persistence lands
/// with the gateway platform phase; expiry + single-use semantics do
/// not change when the backing store does.
#[derive(Debug)]
pub struct ConfirmationRegistry {
    entries: std::sync::Mutex<HashMap<String, ExpiringConfirmation>>,
    ttl: Duration,
}

impl Default for ConfirmationRegistry {
    fn default() -> Self {
        Self {
            entries: std::sync::Mutex::new(HashMap::new()),
            ttl: Duration::from_secs(300),
        }
    }
}

impl ConfirmationRegistry {
    /// Default TTL: 5 minutes.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            entries: std::sync::Mutex::new(HashMap::new()),
            ttl,
        }
    }

    /// 192-bit random token; opaque, not a payload encoding.
    pub fn mint(
        &self,
        payload: impl Into<String>,
        owner_key: impl Into<String>,
    ) -> ExpiringConfirmation {
        let mut raw = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut raw);
        let token = hex_encode(&raw);
        let entry = ExpiringConfirmation {
            token,
            payload: payload.into(),
            owner_key: owner_key.into(),
            expires_at: SystemTime::now() + self.ttl,
        };
        self.entries
            .lock()
            .expect("confirmation registry")
            .insert(entry.token.clone(), entry.clone());
        entry
    }

    /// Consumes a token: exact owner, not expired, exactly once.
    /// Failure reasons are uniform (no expiry vs reuse signaling).
    pub fn consume(
        &self,
        token: &str,
        owner_key: &str,
        now: SystemTime,
    ) -> Option<ExpiringConfirmation> {
        let entry = self
            .entries
            .lock()
            .expect("confirmation registry")
            .remove(token)?;
        if entry.owner_key != owner_key || entry.expires_at <= now {
            // Minted for someone else, or exhausted: treat uniformly as
            // consumed so the token is never resurrected.
            return None;
        }
        Some(entry)
    }

    pub fn len(&self) -> usize {
        self.entries.lock().expect("confirmation registry").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn shared() -> Arc<ConfirmationRegistry> {
    Arc::new(ConfirmationRegistry::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> SystemTime {
        SystemTime::now()
    }

    #[test]
    fn token_is_opaque_and_random() {
        let registry = ConfirmationRegistry::new();
        let a = registry.mint("start wf-1", "owner");
        let b = registry.mint("start wf-1", "owner");
        assert_ne!(a.token, b.token, "tokens must not be predictable");
        assert_eq!(a.token.len(), 48, "192-bit hex");
        assert!(
            !a.token.contains("wf-1"),
            "payload must not leak into the token"
        );
    }

    #[test]
    fn consumed_once_then_gone() {
        let registry = shared();
        let confirm = registry.mint("payload", "owner");
        assert!(registry.consume(&confirm.token, "owner", now()).is_some());
        assert!(registry.consume(&confirm.token, "owner", now()).is_none());
    }

    #[test]
    fn other_users_cannot_consume() {
        let registry = shared();
        let confirm = registry.mint("payload", "owner");
        assert!(
            registry
                .consume(&confirm.token, "attacker", now())
                .is_none()
        );
    }

    #[test]
    fn expired_tokens_are_rejected() {
        let registry = ConfirmationRegistry::with_ttl(Duration::from_secs(1));
        let confirm = registry.mint("payload", "owner");
        let later = now() + Duration::from_secs(5);
        assert!(registry.consume(&confirm.token, "owner", later).is_none());
    }
}
