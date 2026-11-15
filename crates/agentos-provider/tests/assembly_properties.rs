//! Property tests for argument assembly and stream decoding in
//! `agentos-provider`.
//!
//! Each test documents the invariant it pins. Deterministic: proptest's
//! default reproducible RNG config (`Config::default()`); no wall-clock
//! dependence. Cases are bounded (≤ 4 tests here by design) so the suite
//! stays fast and maintainable.

use std::collections::BTreeSet;

use agentos_core::model::ProviderEvent;
use agentos_provider::openai::frame_helpers_for_tests::feed_frames;
use agentos_provider::sse::{SseDecoder, SseEvent};
use agentos_provider::tool_input::{Recovery, parse_tool_input_reported};

use proptest::prelude::*;
use serde_json::Value;

// ---------------------------------------------------------------------------
// PROPERTY A helpers: split-point invariant argument assembly
// ---------------------------------------------------------------------------

/// Alphabet covering JSON punctuation, printable text, escape-relevant
/// backslash, and a multibyte character. Fragment splits happen only at
/// char boundaries, so assembly must be byte-exact regardless of where the
/// provider cut the argument deltas.
const ARG_ALPHABET: &[char] = &['"', '{', '}', ':', ',', 'a', '1', ' ', 'é', '日'];

/// Splits `s` at char boundaries wherever the per-char flag says "cut
/// after this char"; chars past the end of the flag list stay in the last
/// fragment. Adjacent cuts produce empty fragments (the parser tolerates
/// empty argument deltas, as on real gateways).
fn split_at_char_boundaries(s: &str, cut_after: &[bool]) -> Vec<String> {
    let mut parts: Vec<String> = vec![String::new()];
    for (i, ch) in s.chars().enumerate() {
        parts.last_mut().expect("non-empty").push(ch);
        if cut_after.get(i).copied().unwrap_or(false) {
            parts.push(String::new());
        }
    }
    parts
}

/// Builds the SSE frame sequence for one tool call whose arguments arrive
/// in `fragments`: the first frame opens the call (id + name + first
/// fragment), every later fragment arrives as a bare argument delta for
/// the already-open call, then finish_reason + `[DONE]` close the stream.
fn tool_call_frames(name: &str, fragments: &[String]) -> String {
    let mut frames = String::new();
    for (i, fragment) in fragments.iter().enumerate() {
        let mut entry = serde_json::json!({"index": 0});
        if i == 0 {
            entry["id"] = serde_json::json!("call_1");
            entry["function"] = serde_json::json!({"name": name, "arguments": fragment});
        } else if !fragment.is_empty() {
            entry["function"] = serde_json::json!({"arguments": fragment});
        }
        let frame = serde_json::json!({"choices": [{"delta": {"tool_calls": [entry]}}]});
        frames.push_str(&format!(
            "data: {}\n\n",
            serde_json::to_string(&frame).expect("frame is json")
        ));
    }
    frames.push_str("{\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
    frames.push_str("data: [DONE]\n\n");
    frames
}

/// Drives the real frame parser (SSE decode + per-frame accumulation) over
/// a scripted argument stream and returns the terminal outcome: the tool
/// uses of the completed response mapped to comparable tuples, or the
/// first protocol error text.
fn assembly_outcome(frames: &str) -> Result<Vec<(String, String, Value)>, String> {
    let (results, errors) = feed_frames(frames);
    let completed = results
        .into_iter()
        .filter_map(|item| item.ok())
        .find_map(|event| match event {
            ProviderEvent::Completed(response) => Some(*response),
            _ => None,
        })
        .ok_or_else(|| {
            errors
                .first()
                .map(|e| e.to_string())
                .unwrap_or_else(|| "no terminal event".into())
        })?;
    Ok(completed.tool_uses().into_iter().collect())
}

// ---------------------------------------------------------------------------
// PROPERTY B helpers: truncation/corruption recovery guarantees
// ---------------------------------------------------------------------------

/// Builds a strictly valid single JSON object document from sampled
/// scalar members.
fn object_document(members: Vec<(String, Value)>) -> Value {
    let mut obj = serde_json::Map::new();
    for (key, value) in members {
        obj.entry(key).or_insert(value);
    }
    Value::Object(obj)
}

/// Independent reference for "the first complete document present in the
/// raw text" — the only value corruption recovery is permitted to emit.
fn reference_first_document(raw: &str) -> Option<Value> {
    let deserializer = serde_json::Deserializer::from_str(raw);
    deserializer.into_iter::<Value>().next()?.ok()
}

/// Keys of a JSON value: object members, or the empty set otherwise.
fn keys_of(value: &Value) -> BTreeSet<String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, _)| key.clone())
        .collect()
}

/// Byte-severed prefix of `raw`, clamped to the nearest char boundary
/// (Rust strings are valid UTF-8; HTTP/SSE byte-frame guarantees cover the
/// transport, and `parse_tool_input_reported` speaks `&str`).
fn char_safe_prefix(raw: &str, mut pos: usize) -> String {
    pos = pos.clamp(1, raw.len());
    while !raw.is_char_boundary(pos) {
        pos -= 1;
    }
    raw[..pos].to_owned()
}

/// Inserts one garbage token at the nearest lower char boundary of a
/// strictly interior offset (never before the first or after the last
/// char), so the corruption is genuinely mid-document.
fn corrupt_interior(raw: &str, mut pos: usize, garbage: &str) -> String {
    pos = pos.clamp(1, raw.len().saturating_sub(1));
    while raw.len() > 1 && !raw.is_char_boundary(pos) {
        pos -= 1;
    }
    if pos == 0 || pos >= raw.len() {
        pos = 1; // tiny docs (len<=2): always genuinely interior-adjacent
    }
    let mut out = String::with_capacity(raw.len() + garbage.len());
    out.push_str(&raw[..pos]);
    out.push_str(garbage);
    out.push_str(&raw[pos..]);
    out
}

// ---------------------------------------------------------------------------
// PROPERTY C helpers: SSE decoder chunk-size invariance
// ---------------------------------------------------------------------------

/// Reference decode: whole byte sequence in one push (the spec: blocks are
/// terminated by `\n\n` / `\r\n\r\n`; no other boundary may move events).
fn decode_all_in_one_push(bytes: &[u8]) -> Result<Vec<SseEvent>, ()> {
    let mut decoder = SseDecoder::new();
    let mut events = decoder.push(bytes).map_err(|_| ())?;
    events.extend(decoder.finish().map_err(|_| ())?);
    Ok(events)
}

/// Same stream delivered in fixed-size chunks, concatenated.
fn decode_in_chunks(bytes: &[u8], chunk_size: usize) -> Result<Vec<SseEvent>, ()> {
    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    for chunk in bytes.chunks(chunk_size) {
        events.extend(decoder.push(chunk).map_err(|_| ())?);
    }
    events.extend(decoder.finish().map_err(|_| ())?);
    Ok(events)
}

// ---------------------------------------------------------------------------
// The properties
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(256))]

    /// PROPERTY A (invariant pinned): argument accumulation is
    /// split-point invariant. An arbitrary argument string split at ANY
    /// set of char boundaries (delivered across arbitrary argument
    /// deltas) assembles to the same final tool use and the same
    /// success/failure class as the unsplit stream. Splitting inside a
    /// byte is out of scope: HTTP/SSE guarantees byte frames (and the
    /// transport-side chunk case is PROPERTY C's domain).
    #[test]
    fn tool_argument_assembly_is_split_point_invariant(
        raw in proptest::collection::vec(
            proptest::sample::select(ARG_ALPHABET.to_vec()),
            0..24usize,
        ),
        cut_after in proptest::collection::vec(proptest::arbitrary::any::<bool>(), 0..32usize),
    ) {
        let raw: String = raw.into_iter().collect();
        let unsplit = assembly_outcome(&tool_call_frames("do_thing", std::slice::from_ref(&raw)));
        let fragments = split_at_char_boundaries(&raw, &cut_after);
        let split = assembly_outcome(&tool_call_frames("do_thing", &fragments));

        // Same success/failure class, and on success the identical
        // (id, name, parsed input) tuple — regardless of delta split points.
        match (&unsplit, &split) {
            (Ok(unsplit_uses), Ok(split_uses)) => prop_assert_eq!(unsplit_uses, split_uses),
            (Err(unsplit_err), Err(split_err)) => prop_assert_eq!(unsplit_err, split_err),
            _ => prop_assert!(false, "success/failure class diverged across split points"),
        }
    }

    /// PROPERTY B (invariant pinned, truncation): severing a valid JSON
    /// object document gives either `Err`, or `Ok` with
    /// `Recovery::Truncated` (the EOF-truncation repair), and the parsed
    /// value NEVER introduces a key that was not in the original document
    /// — bytes beyond the cut point are never invented, so a locally
    /// truncated model can never be dispatched with fabricated arguments.
    /// (The `k == 0` control asserts the untouched document reports
    /// `Complete`, so `Truncated` really does mark recovery.)
    #[test]
    fn truncated_tool_input_never_invents_keys(
        members in proptest::collection::vec(
            (prop::string::string_regex("[a-z]{1,4}").unwrap(), proptest::sample::select(vec![
                serde_json::json!("v1"), serde_json::json!(2), serde_json::json!(true),
            ])),
            1..5usize,
        ),
        cut in proptest::num::u8::ANY,
    ) {
        let doc = object_document(members);
        let raw = serde_json::to_string(&doc).expect("serializable doc");
        let prefix = char_safe_prefix(&raw, 1 + (cut as usize) % raw.len());

        // Control: the intact document is strict and Complete.
        let (whole, recovery) = parse_tool_input_reported(&raw)
            .unwrap_or_else(|message| panic!("the source document itself must parse: {message}"));
        prop_assert_eq!(recovery, Recovery::Complete, "intact document recovery class");

        if let Ok((value, recovery)) = parse_tool_input_reported(&prefix) {
            if prefix != raw {
                prop_assert_eq!(recovery, Recovery::Truncated,
                    "a strict prefix must never pass as Complete");
            }
            if let Some(obj) = value.as_object() {
                for key in obj.keys() {
                    prop_assert!(keys_of(&whole).contains(key),
                        "repaired value invented key {key:?} absent from the original document");
                }
            }
        }
    }

    /// PROPERTY B (invariant pinned, non-EOF corruption): inserting
    /// garbage mid-document gives either `Err`, or a value equal to the
    /// FIRST complete document of the raw text (independently computed) —
    /// never a silently-successful parse of the shifted/garbage tail.
    #[test]
    fn corrupted_tool_input_never_succeeds_with_garbage(
        members in proptest::collection::vec(
            (prop::string::string_regex("[a-z]{1,4}").unwrap(), proptest::sample::select(vec![
                serde_json::json!("v1"), serde_json::json!(2), serde_json::json!(true),
            ])),
            1..5usize,
        ),
        pos in proptest::num::u8::ANY,
        garbage in proptest::sample::select(vec!["]", "%%%", "z", "§"]),
    ) {
        let raw = serde_json::to_string(&object_document(members)).expect("serializable doc");
        let corrupted = corrupt_interior(&raw, 1 + (pos as usize) % raw.len(), garbage);

        if let Ok((value, _recovery)) = parse_tool_input_reported(&corrupted) {
            prop_assert!(reference_first_document(&corrupted).is_some(),
                "corrupted input succeeded although no complete document exists");
            prop_assert_eq!(&value, &reference_first_document(&corrupted).unwrap(),
                "a corrupted document parsed to something other than its first complete document");
        }
    }

    /// PROPERTY C (invariant pinned): the SSE decoder is chunk-size
    /// invariant — an arbitrary byte stream (kept < 1 MiB, well under the
    /// 8 MiB buffer cap, so `Overflow` cannot confound the property)
    /// decoded in arbitrary chunk sizes produces the same event sequence
    /// as decoding it in one push.
    #[test]
    fn sse_decode_is_chunk_size_invariant(
        bytes in proptest::collection::vec(proptest::arbitrary::any::<u8>(), 0..1500usize),
        chunk_size in 1usize..64,
    ) {
        let reference = decode_all_in_one_push(&bytes).expect("reference decode");
        let chunked = decode_in_chunks(&bytes, chunk_size).expect("chunked decode");
        prop_assert_eq!(reference, chunked,
            "event sequence differs when the same bytes arrive in chunks of {}", chunk_size);
    }
}
