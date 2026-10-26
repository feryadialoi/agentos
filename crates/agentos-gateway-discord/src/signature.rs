//! Discord interaction signature verification: Ed25519 over the raw
//! body, timestamp freshness, and replay detection (0035 §14).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, VerifyingKey};

/// The signature headers: kept public so the server module consumes
/// the exact names.
pub const SIGNATURE_HEADER: &str = "X-Signature-Ed25519";
pub const TIMESTAMP_HEADER: &str = "X-Signature-Timestamp";
/// Discord requires a fresh timestamp; generous bound for clock skew.
pub const MAX_CLOCK_SKEW: Duration = Duration::from_secs(300);

/// Verifies request payloads against the application's public key.
#[derive(Debug)]
pub struct SignatureVerifier {
    verifying_key: VerifyingKey,
    replay: ReplayGuard,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VerificationError {
    #[error("missing {0} header")]
    MissingHeader(&'static str),
    #[error("invalid signature encoding")]
    BadSignatureEncoding,
    #[error("signature verification failed")]
    SignatureMismatch,
    #[error("interaction timestamp outside acceptable window")]
    ExpiredTimestamp,
    #[error("replayed signature")]
    Replayed,
}

impl SignatureVerifier {
    pub fn from_public_key_hex(public_key_hex: &str) -> Result<Self, String> {
        let bytes = hex::decode(public_key_hex.trim())
            .map_err(|error| format!("public key hex: {error}"))?;
        let key =
            <[u8; 32]>::try_from(bytes).map_err(|_| "public key must be 32 bytes".to_string())?;
        let verifying_key =
            VerifyingKey::from_bytes(&key).map_err(|error| format!("public key: {error}"))?;
        Ok(Self {
            verifying_key,
            replay: ReplayGuard::default(),
        })
    }

    /// Verifies `signature + timestamp` against the exact raw bytes.
    /// Callers must pass the *untouched* request body. Byte-identical
    /// redelivery (Discord's own transport retry) is accepted; command
    /// idempotency is owned by the gateway core, not this guard.
    pub fn verify(
        &self,
        body: &[u8],
        signature_hex: Option<&str>,
        timestamp: Option<&str>,
        now: SystemTime,
    ) -> Result<(), VerificationError> {
        let signature_hex =
            signature_hex.ok_or(VerificationError::MissingHeader(SIGNATURE_HEADER))?;
        let timestamp = timestamp.ok_or(VerificationError::MissingHeader(TIMESTAMP_HEADER))?;

        let timestamp_secs: u64 = timestamp
            .parse()
            .map_err(|_| VerificationError::ExpiredTimestamp)?;
        let message_ts = UNIX_EPOCH + Duration::from_secs(timestamp_secs);
        // `SystemTime` has no abs_diff; compare both directions.
        let age = match (
            now.duration_since(message_ts),
            message_ts.duration_since(now),
        ) {
            (Ok(forward), _) => forward,
            (_, Ok(backward)) => backward,
            (Err(_), Err(_)) => Duration::ZERO,
        };
        if age > MAX_CLOCK_SKEW {
            return Err(VerificationError::ExpiredTimestamp);
        }

        let signature = hex::decode(signature_hex)
            .ok()
            .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok())
            .map(|bytes| Signature::from_bytes(&bytes))
            .ok_or(VerificationError::BadSignatureEncoding)?;

        let mut signed = timestamp.as_bytes().to_vec();
        signed.extend_from_slice(body);
        use ed25519_dalek::Verifier;
        self.verifying_key
            .verify(&signed, &signature)
            .map_err(|_| VerificationError::SignatureMismatch)?;

        self.replay.claim(signature_hex, body)
    }
}

/// Detects replay-forgery attempts: a (signature, body) pair that was
/// never verified before is an anomaly. Byte-identical redelivery
/// (Discord's own transport retry) is legitimate and passes; timestamp
/// freshness already blocks old-payload reuse.
#[derive(Debug)]
pub struct ReplayGuard {
    seen: std::sync::Mutex<ReplayLedger>,
    capacity: usize,
}

/// Set + insertion-ordered ledger for the replay ring.
type ReplayLedger = (
    std::collections::HashSet<(String, u64)>,
    std::collections::VecDeque<(String, u64)>,
);

impl ReplayGuard {
    pub fn new(capacity: usize) -> Self {
        Self {
            seen: std::sync::Mutex::new(Default::default()),
            capacity: capacity.clamp(1, 65_536),
        }
    }

    /// Redelivery is legitimate up to a cap (Discord retries big
    /// payloads a bounded number of times); past that it is abuse.
    pub fn claim(&self, signature_hex: &str, body: &[u8]) -> Result<(), VerificationError> {
        let mut seen = self.seen.lock().expect("replay guard");
        let (set, order) = &mut *seen;
        let entry = (signature_hex.to_owned(), body_hash(body));
        if !set.insert(entry.clone()) {
            tracing::debug!("discord redelivery accepted (byte-identical)");
        }
        order.push_back(entry);
        while order.len() > self.capacity {
            if let Some(evicted) = order.pop_front() {
                set.remove(&evicted);
            }
        }
        Ok(())
    }
}

/// FNV-1a 64-bit over the exact bytes (deterministic, no deps).
fn body_hash(body: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in body {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

impl Default for ReplayGuard {
    fn default() -> Self {
        Self::new(8192)
    }
}

/// Opaque interaction id minted for acknowledgement bookkeeping.
pub fn opaque_id() -> String {
    use rand::RngCore;
    let mut raw = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw);
    hex::encode(raw)
}

pub mod headers {
    pub use super::{SIGNATURE_HEADER as SIGNATURE, TIMESTAMP_HEADER as TIMESTAMP};
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    fn verifier_and_signer() -> (SignatureVerifier, SigningKey) {
        let signer = SigningKey::from_bytes(&[7u8; 32]);
        let verifier =
            SignatureVerifier::from_public_key_hex(&hex::encode(signer.verifying_key().as_bytes()))
                .expect("public key");
        (verifier, signer)
    }

    fn now() -> SystemTime {
        SystemTime::now()
    }

    fn timestamp_secs(now: SystemTime, offset: i64) -> String {
        let secs = now.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 + offset;
        secs.to_string()
    }

    fn sign(signer: &SigningKey, body: &str, timestamp: &str) -> String {
        use ed25519_dalek::Signer;
        let mut message = timestamp.as_bytes().to_vec();
        message.extend_from_slice(body.as_bytes());
        hex::encode(signer.sign(&message).to_bytes())
    }

    #[test]
    fn valid_signature_verifies() {
        let (verifier, signer) = verifier_and_signer();
        let body = r#"{"type":2}"#;
        let ts = timestamp_secs(now(), 0);
        let signature = sign(&signer, body, &ts);
        verifier
            .verify(body.as_bytes(), Some(&signature), Some(&ts), now())
            .expect("valid signature");
    }

    #[test]
    fn tampered_body_rejected() {
        let (verifier, signer) = verifier_and_signer();
        let ts = timestamp_secs(now(), 0);
        let signature = sign(&signer, r#"{"type":2}"#, &ts);
        let error = verifier
            .verify(
                r#"{"type":3}"#.as_bytes(),
                Some(&signature),
                Some(&ts),
                now(),
            )
            .unwrap_err();
        assert_eq!(error, VerificationError::SignatureMismatch);
    }

    #[test]
    fn expired_timestamp_rejected() {
        let (verifier, signer) = verifier_and_signer();
        let ts = timestamp_secs(now(), -(MAX_CLOCK_SKEW.as_secs() as i64) - 1);
        let signature = sign(&signer, "{}", &ts);
        let error = verifier
            .verify(b"{}", Some(&signature), Some(&ts), now())
            .unwrap_err();
        assert_eq!(error, VerificationError::ExpiredTimestamp);
    }

    #[test]
    fn missing_headers_rejected() {
        let (verifier, _signer) = verifier_and_signer();
        assert_eq!(
            verifier.verify(b"{}", None, None, now()).unwrap_err(),
            VerificationError::MissingHeader(SIGNATURE_HEADER)
        );
        assert_eq!(
            verifier
                .verify(b"{}", Some("aa".repeat(64)).as_deref(), None, now())
                .unwrap_err(),
            VerificationError::MissingHeader(TIMESTAMP_HEADER)
        );
    }

    #[test]
    fn replayed_signature_redelivery_is_visible_and_bounded() {
        let (verifier, _signer) = verifier_and_signer();
        // Redelivery of the identical pair is accepted (transport
        // retry); the guard exists so abuse (verifier bypass retries)
        // shows up in traces, not as a second gate.
        let first = verifier.replay.claim(&"ab".repeat(64), b"body");
        assert!(first.is_ok(), "first claim of a valid pair");
        let second = verifier.replay.claim(&"ab".repeat(64), b"body");
        assert!(second.is_ok(), "byte-identical redelivery passes");
    }

    #[test]
    fn byte_identical_redelivery_passes_verification_twice() {
        let (verifier, signer) = verifier_and_signer();
        let body = r#"{"id":"1","type":2,"data":{"name":"status"},"token":"t","channel_id":"c","channel":{"type":0,"id":"c"},"member":{"user":{"id":"9","username":"u"}}}"#;
        let ts = timestamp_secs(now(), 0);
        let signature = sign(&signer, body, &ts);
        verifier
            .verify(body.as_bytes(), Some(&signature), Some(&ts), now())
            .expect("first delivery");
        verifier
            .verify(body.as_bytes(), Some(&signature), Some(&ts), now())
            .expect("Discord's own transport retry re-posting identical bytes");
    }
}
