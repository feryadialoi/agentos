//! Path helpers used by the executor's file matching.

/// Normalize `./`-prefixed candidates to bare workspace-relative paths.
pub fn normalize(path: &str) -> String {
    path.trim_start_matches("./").to_owned()
}

pub fn flatten(paths: &[String]) -> Vec<String> {
    let mut paths: Vec<String> = paths.iter().map(|p| normalize(p)).collect();
    paths.sort();
    paths.dedup();
    paths
}
