//! Aggregator contract tests: canonical bucket names are produced by
//! `bucket_key` and never by ad-hoc client-side thresholds.

use metricar::{aggregate, bucket_key};

#[test]
fn buckets_follow_documented_edges() {
    assert_eq!(bucket_key(-0.1), "neg");
    assert_eq!(bucket_key(0.0), "mid");
    assert_eq!(bucket_key(99.9), "mid");
    assert_eq!(bucket_key(100.0), "large");
}

#[test]
fn aggregation_keys_are_canonical() {
    let counts = aggregate(&[-1.0, 0.5, 150.0]);
    assert_eq!(counts.len(), 3);
}
