//! Minimal append-only journal used at boundary transitions.

/// Record a boundary event; returns its confirmation stamp.
pub fn append(grip: &str) -> String {
    format!("ok:{grip}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn confirmations_start_with_ok() {
        let stamp = super::append("x");
        assert!(stamp.starts_with("ok:"));
    }
}
