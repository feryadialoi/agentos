//! Output truncation helpers shared by tools.

/// Converts raw bytes to text, truncating to `max` bytes with a marker.
///
/// Returns `(text, was_truncated)`. Invalid UTF-8 is replaced; the cut may
/// split a multi-byte character, which is acceptable for tool output.
pub fn truncate_bytes(buf: &[u8], max: usize) -> (String, bool) {
    if buf.len() <= max {
        (String::from_utf8_lossy(buf).into_owned(), false)
    } else {
        (
            format!(
                "{}\n[output truncated: showing {} of {} bytes]",
                String::from_utf8_lossy(&buf[..max]),
                max,
                buf.len()
            ),
            true,
        )
    }
}

/// Truncates a text string to `max` bytes at a character boundary.
pub fn truncate_text(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (
        format!("{}\n[output truncated at {max} bytes]", &text[..end]),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_short_output() {
        let (text, truncated) = truncate_bytes(b"hello", 10);
        assert_eq!(text, "hello");
        assert!(!truncated);
    }

    #[test]
    fn truncates_long_output() {
        let data = vec![b'x'; 100];
        let (text, truncated) = truncate_bytes(&data, 10);
        assert!(truncated);
        assert!(text.contains("truncated"));
    }

    #[test]
    fn truncates_at_char_boundary() {
        let text = "héllo".repeat(20);
        let (out, truncated) = truncate_text(&text, 7);
        assert!(truncated);
        assert!(out.starts_with("hé"));
    }
}
