//! Text pretty-printer used by integration tooling; not part of the
//! pruning policy. Its unit tests pin the surface contract.

pub fn line(kind: &str, subject: &str) -> String {
    format!("[{kind}] {subject}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_lines() {
        assert_eq!(line("op", "resize_image"), "[op] resize_image");
    }
}
