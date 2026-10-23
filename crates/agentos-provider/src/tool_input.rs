//! Tool-call argument assembly boundary.
//!
//! Streaming providers deliver tool-call arguments in text fragments
//! that the accumulator concatenates ahead of any JSON knowledge. A
//! run therefore fails *at the end* when the assembled string does not
//! parse — and truncation (a cut-off stream, a provider error after
//! argument streaming began) is the reproducible root cause, not
//! arbitrary corruption.
//!
//! [`parse_tool_input`] closes that boundary: strict parse first, then
//! a bounded repair for truncated JSON (close an open string, then
//! balance open braces/brackets in LIFO order). Bytes beyond the
//! truncation point are never *invented* — repaired objects contain
//! only what the provider actually sent.

use serde_json::Value;

/// Bound on any provider-sent text embedded in an error message.
const ERROR_PREVIEW_MAX: usize = 256;

/// Parses a tool call's assembled argument string into a JSON value.
///
/// `""` and whitespace parse as an empty object (providers synthesise
/// zero-ARGUMENT calls that way). Truncated documents are balanced and
/// retried once; only the balanced parse succeeding recovers the call.
pub fn parse_tool_input(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    match serde_json::from_str(raw) {
        Ok(value) => Ok(value),
        Err(strict_error) => {
            let text = strict_error.to_string();
            let repaired = if text.contains("trailing characters") {
                // A complete document followed by a duplicated or stray
                // fragment: take the leading document, discard the rest.
                first_document(raw)
            } else {
                balance_truncated(raw)
            };
            serde_json::from_str(&repaired).map_err(|_| {
                // The provider sent text we cannot parse into tool
                // arguments. Attach a bounded preview so the failure is
                // diagnosable from the execution record alone
                // (truncated stream vs. non-JSON junk vs. reasoning
                // text leaked into `arguments`).
                let preview = preview_for_error(raw);
                format!("malformed tool input JSON ({strict_error}; got: {preview})")
            })
        }
    }
}

/// Flattened, length-bounded view of the raw arguments for an error
/// message. Never invented content: only what the provider sent.
fn preview_for_error(raw: &str) -> String {
    let mut preview = String::with_capacity(raw.len().min(ERROR_PREVIEW_MAX));
    for ch in raw.chars() {
        if ch.is_control() || (ch.is_whitespace() && ch != ' ') {
            preview.push(' ');
        } else {
            preview.push(ch);
        }
        if preview.len() >= ERROR_PREVIEW_MAX {
            break;
        }
    }
    if preview.len() < raw.len() {
        preview.push_str("…");
    }
    preview
}

/// Extracts the first complete JSON document from a stream of bytes
/// that may carry more (or garbage) after it.
fn first_document(raw: &str) -> String {
    let deserializer = serde_json::Deserializer::from_str(raw);
    let mut stream = deserializer.into_iter::<Value>();
    match stream.next() {
        Some(Ok(value)) => value.to_string(),
        _ => raw.to_owned(),
    }
}

/// Bounded repair for stream truncation: closes an open string, then
/// appends the closers of every open bracket in reverse order.
fn balance_truncated(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    out.push_str(raw);
    let mut in_string = false;
    let mut escaped = false;
    let mut stack: Vec<u8> = Vec::new();
    for byte in raw.bytes() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            _ if !in_string => {
                if byte == b'{' || byte == b'[' {
                    stack.push(byte);
                } else if byte == b'}' || byte == b']' {
                    stack.pop();
                }
            }
            _ => {}
        }
    }
    if in_string {
        // Close an unterminated string; escape-aware scan means a
        // trailing backslash cannot orphan the quote.
        if escaped {
            out.pop();
        }
        out.push('"');
    }
    for open in stack.into_iter().rev() {
        out.push(match open {
            b'{' => '}',
            _ => ']',
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_counts_as_no_args() {
        assert_eq!(parse_tool_input("").unwrap(), json!({}));
        assert_eq!(parse_tool_input("   \n").unwrap(), json!({}));
    }

    #[test]
    fn strict_document_passes_untouched() {
        let value = parse_tool_input(r#"{"path": "src/a.rs", "n": 3}"#).unwrap();
        assert_eq!(value, json!({"path": "src/a.rs", "n": 3}));
    }

    #[test]
    fn truncated_by_stream_cut_recovers() {
        // Cut mid-string, then mid-object: the provider's arg stream
        // died before completing the document.
        let value = parse_tool_input(r#"{"command": "cargo te"#).unwrap();
        assert_eq!(value, json!({"command": "cargo te"}));
        let nested = parse_tool_input(r#"{"opts": {"path": "src/"#).unwrap();
        assert_eq!(nested, json!({"opts": {"path": "src/"}}));
        let array = parse_tool_input(r#"{"paths": ["a.rs", "b.rs"#).unwrap();
        assert_eq!(array, json!({"paths": ["a.rs", "b.rs"]}));
    }

    #[test]
    fn escaped_string_edge_recovers() {
        // A trailing lone backslash opens an incomplete escape; the only
        // honest repair drops it rather than inventing the next byte.
        let value = parse_tool_input(r#"{"note": "a\"#).unwrap();
        assert_eq!(value, json!({"note": "a"}));
    }

    #[test]
    fn irreparable_garbage_still_fails_with_context() {
        let err = parse_tool_input("{{{ not json })).").unwrap_err();
        assert!(err.starts_with("malformed tool input JSON"), "{err}");
    }

    #[test]
    fn trailing_duplicate_fragment_takes_the_first_document() {
        // Real-world form (seen live): a complete argument document
        // followed by a re-sent fragment — strict parse reports
        // "trailing characters"; recovery keeps the leading document.
        let value = parse_tool_input(r#"{"path": "x"}{"cmd""#).unwrap();
        assert_eq!(value, json!({"path": "x"}));
    }

    #[test]
    fn failure_error_carries_bounded_preview() {
        let err = parse_tool_input("undefined").unwrap_err();
        assert!(err.contains("got: undefined"), "{err}");

        let long: String = "x".repeat(ERROR_PREVIEW_MAX + 40);
        let err = parse_tool_input(&long).unwrap_err();
        assert!(err.contains('…'), "{err}");
        // Bounded: never ship the whole payload in an error message.
        assert!(err.len() < 400, "error too long: {}", err.len());
    }

    #[test]
    fn preview_flattens_control_characters() {
        let err = parse_tool_input("{'a': 1\u{0001}}").unwrap_err();
        assert!(!err.contains('\u{0001}'), "{err}");
    }
}
