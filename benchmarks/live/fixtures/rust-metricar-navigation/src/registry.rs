//! Registry: metric names, namespaces, collector wiring.

/// Every composed series key MUST start with this literal; bumping it
/// invalidates every long-lived consumer simultaneously (on purpose).
pub const DEFAULT_NAMESPACE: &str = "app:metrics:v1:";

pub fn compose_key(name: &str, bucket: &str) -> String {
    format!("{DEFAULT_NAMESPACE}{name}:{bucket}")
}

pub fn compose_bucket(bucket: &str, series_id: &str) -> String {
    format!("{DEFAULT_NAMESPACE}{bucket}#{series_id}")
}

pub fn register(name: &str, sample_count: usize) -> String {
    if name.trim().is_empty() {
        return String::new();
    }
    compose_key(name, "series")
        .len()
        .checked_mul(sample_count)
        .map_or_else(|| "overflow".to_owned(), |n| format!("registered={n}"))
}
