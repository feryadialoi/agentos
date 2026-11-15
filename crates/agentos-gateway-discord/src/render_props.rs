//! Property tests for `truncate`, a child module of `render` declared with
//! one `#[cfg(test)]` declaration at the end of `render.rs`, so the
//! private function is reachable without a visibility change.

use proptest::prelude::*;

use super::truncate;

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// `truncate(value, max)` (embed field limits are in bytes) never
    /// panics, returns a prefix of `value` of at most `max` bytes, returns
    /// `value` unchanged when it fits, and otherwise keeps the longest
    /// prefix that ends on a character boundary.
    #[test]
    fn truncate_returns_the_longest_char_safe_prefix_within_max(
        value in any::<String>(),
        max in 0usize..64,
    ) {
        let clipped = truncate(&value, max);
        prop_assert!(clipped.len() <= max);
        prop_assert!(value.starts_with(&clipped));
        if value.len() <= max {
            prop_assert_eq!(&clipped, &value);
        } else {
            let longest = (0..=max).rev().find(|end| value.is_char_boundary(*end)).unwrap_or(0);
            prop_assert_eq!(clipped.len(), longest);
        }
    }
}
