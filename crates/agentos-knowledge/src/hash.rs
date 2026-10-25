//! Dependency-free deterministic hashing for change detection.
//!
//! FNV-1a 64-bit. Used for document fingerprints and dedupe keys; strong
//! enough for local change detection (fingerprint = size + mtime + hash),
//! not a cryptographic primitive.

/// Computes the FNV-1a 64-bit hash of `bytes`.
#[must_use]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Hex string of [`fnv1a64`] — stable, human-visible content identity.
#[must_use]
pub fn content_id(bytes: &[u8]) -> String {
    format!("{:016x}", fnv1a64(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_deterministic_and_prefix_insensitive() {
        assert_eq!(fnv1a64(b"hello"), fnv1a64(b"hello"));
        assert_ne!(fnv1a64(b"hello"), fnv1a64(b"hell"));
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn content_id_matches_fnv_hex() {
        assert_eq!(content_id(b"a"), format!("{:016x}", fnv1a64(b"a")));
    }
}
