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
//! balance open braces/brackets in LIFO order), or taking the first
//! complete document when the provider concatenated payloads. Bytes
//! beyond the truncation point are never *invented* — repaired objects
//! contain only what the provider actually sent.

use serde_json::Value;
use serde_json::error::Category;

/// Bound on any provider-sent text embedded in an error message.
const ERROR_PREVIEW_MAX: usize = 256;

/// How the parsed result was produced.
///
/// `Repaired` and `Truncated` mark provider input that was not a single,
/// strictly valid JSON document. Callers must surface that so a locally
/// truncated model can never be mistaken for a deliberate answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The assembled arguments parsed as sent.
    Complete,
    /// Bytes after the first complete document were dropped (a
    /// concatenated or re-sent payload). The kept document is whole.
    Repaired,
    /// The document ended early (EOF) and closers were appended. The
    /// value holds only bytes the provider sent, but the arguments are
    /// incomplete, so the call must not run.
    Truncated,
}

/// Parses a tool call's assembled argument string into a JSON value.
///
/// Backward-compatible wrapper over [`parse_tool_input_reported`] for
/// callers that only need the value.
///
/// `""` and whitespace parse as an empty object (providers synthesize
/// zero-ARGUMENT calls that way). Truncated documents are balanced and
/// retried once; only the balanced parse succeeding recovers the call.
pub fn parse_tool_input(raw: &str) -> Result<Value, String> {
    parse_tool_input_reported(raw).map(|(value, _)| value)
}

/// Like [`parse_tool_input`], but reports whether recovery was applied.
pub fn parse_tool_input_reported(raw: &str) -> Result<(Value, Recovery), String> {
    if raw.trim().is_empty() {
        return Ok((Value::Object(Default::default()), Recovery::Complete));
    }
    match serde_json::from_str(raw) {
        Ok(value) => Ok((value, Recovery::Complete)),
        Err(strict_error) => {
            // Structural classification, not error-text matching:
            // only a genuine EOF (the provider stream was cut) may be
            // closed by repair. Any other syntax failure is
            // mid-document corruption; inventing closers there turns
            // garbage into plausible-but-wrong JSON, so the only
            // permitted recovery is the FIRST complete document
            // (duplicated/concatenated payloads) — otherwise fail.
            match repair_candidate(raw, &strict_error) {
                Some((repaired, recovery)) => serde_json::from_str(&repaired)
                    .map(|value| (value, recovery))
                    .map_err(|_| recovery_failed_message(&strict_error, raw)),
                None => Err(recovery_failed_message(&strict_error, raw)),
            }
        }
    }
}

/// Chooses the repair candidate for a failed strict parse.
///
/// Structural rule, no error-text sniffing: mid-document (non-EOF)
/// corruption never gets closers invented — the only permitted escape
/// is the first complete document of a concatenated payload. A
/// truncated document (parser reported EOF and no leading document
/// exists — a leading doc would surface as "trailing characters"
/// instead) may be closed by balancing.
fn repair_candidate(raw: &str, strict_error: &serde_json::Error) -> Option<(String, Recovery)> {
    if strict_error.classify() == Category::Eof {
        return Some((balance_truncated(raw), Recovery::Truncated));
    }
    first_complete_document(raw).map(|doc| (doc.to_string(), Recovery::Repaired))
}

/// Error message for arguments that cannot be repaired. Bounded
/// preview so the failure is diagnosable from the execution record
/// alone (truncated stream vs. non-JSON junk vs. reasoning text
/// leaked into `arguments`).
fn recovery_failed_message(strict_error: &serde_json::Error, raw: &str) -> String {
    format!(
        "malformed tool input JSON ({strict_error}; got: {})",
        bounded_preview(raw)
    )
}

/// Length-bounded, flattened view of the raw arguments for error
/// messages and recovery warnings. Never invented content: only what
/// the provider sent.
pub(crate) fn bounded_preview(raw: &str) -> String {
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
        preview.push('…');
    }
    preview
}

/// Extracts the first complete JSON document from a stream of bytes
/// that may carry more (or garbage) after it.
fn first_complete_document(raw: &str) -> Option<Value> {
    let deserializer = serde_json::Deserializer::from_str(raw);
    let mut stream = deserializer.into_iter::<Value>();
    stream.next()?.ok()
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

    #[test]
    fn truncated_input_reports_truncated_recovery() {
        let (value, recovery) = parse_tool_input_reported(r#"{"path": "src/"#).unwrap();
        assert_eq!(recovery, Recovery::Truncated);
        assert_eq!(value, json!({"path": "src/"}));
        let (value, recovery) = parse_tool_input_reported(r#"{"a": 1"#).unwrap();
        assert_eq!(recovery, Recovery::Truncated);
        assert_eq!(value, json!({"a": 1}));
    }

    #[test]
    fn document_reported_provided_as_a_single_correct_piece_gives_proper_answer() {
        // Strictly valid input must never be marked as recovered:
        // executor-side diagnostics key on Recovery.
        let (value, recovery) = parse_tool_input_reported(r#"{"path": "src"}"#).unwrap();
        assert_eq!(recovery, Recovery::Complete);
        assert_eq!(value, json!({"path": "src"}));
    }

    #[test]
    fn duplicated_payload_reports_first_document_as_recovery() {
        let (value, recovery) =
            parse_tool_input_reported(r#"{"path": "x.txt"}{"path": "y.rs"}"#).unwrap();
        assert_eq!(recovery, Recovery::Repaired);
        assert_eq!(value, json!({"path": "x.txt"}));
    }

    #[test]
    fn mid_document_corruption_fails_instead_of_fabricating() {
        // Regression for the old text-substring classifier: this
        // shifted/concatenated fragment used to be fed to
        // `balance_truncated`, which closed the dangling string and
        // brace and produced a *plausible-but-wrong* object, dispatching
        // the tool with garbage. The structural classifier sees a
        // non-EOF syntax error and rejects outright.
        let raw = r#"{"path": "},{"path""#;
        let err = parse_tool_input_reported(raw).unwrap_err();
        assert!(err.starts_with("malformed tool input JSON"), "{err}");

        // Same shape with a mid-document defect that is not EOF:
        // a missing colon must not become a repaired object either.
        let err = parse_tool_input(r#"{"path": "a.rs" "mode": "r"}"#).unwrap_err();
        assert!(err.starts_with("malformed tool input JSON"), "{err}");
    }

    #[test]
    fn concatenated_partial_second_payload_keeps_first_document() {
        // A complete leading document followed by a re-sent fragment:
        // the first document wins and the call stays executable with a
        // *known* argument value.
        let (value, recovery) = parse_tool_input_reported(r#"{"path": "x.txt"}, {"path""#).unwrap();
        assert_eq!(recovery, Recovery::Repaired);
        assert_eq!(value, json!({"path": "x.txt"}));
    }
}
