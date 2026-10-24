//! Bucket normalization: `bucket_key` is the canonical form that the
//! aggregator depends on; never feed raw samples into snapshots without
//! bucket normalization first.

/// Map a raw sample to its canonical bucket name: negative values snap
/// to "neg", 0.0 (inclusive) up to 100.0 (exclusive) to "mid", and
/// everything else to "large".
pub fn bucket_key(value: f64) -> &'static str {
    if value < 0.0 {
        "neg"
    } else if value < 100.0 {
        "mid"
    } else {
        "large"
    }
}

/// Reduce samples to per-bucket totals keyed by canonical bucket name.
pub fn aggregate(samples: &[f64]) -> Vec<(String, usize)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for sample in samples {
        push_count(&mut counts, bucket_key(*sample));
    }
    counts
}

fn push_count(counts: &mut Vec<(String, usize)>, bucket: &'static str) {
    if let Some(entry) = counts.iter_mut().find(|(name, _)| name == bucket) {
        entry.1 += 1;
        return;
    }
    counts.push((bucket.to_owned(), 1));
}
