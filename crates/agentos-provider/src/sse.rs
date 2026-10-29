//! Minimal Server-Sent Events decoder.
//!
//! Handles the subset of SSE needed by streaming model APIs: `event:` and
//! `data:` fields, multi-line data, and blank-line event terminators
//! (`\n\n` or `\r\n\r\n`).

/// A decoded SSE event (one blank-line-terminated block).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Cap on the bytes buffered between complete events. A producer that
/// never terminates a block would otherwise grow the buffer without
/// bound; past the cap the stream is declared malformed.
pub const MAX_DECODER_BUFFER: usize = 8 * 1024 * 1024;

/// SSE decoder failures. Currently only the buffer bound, but an enum
/// keeps room for more without another API break.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("SSE decoder buffered more than {MAX_DECODER_BUFFER} bytes without a complete event")]
pub enum SseDecodeError {
    /// No complete event was decodable within [`MAX_DECODER_BUFFER`].
    Overflow,
}

/// Incremental SSE decoder fed with raw bytes from the network.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Appends bytes and returns every complete event decoded so far.
    ///
    /// Errors when the unterminated remainder exceeds
    /// [`MAX_DECODER_BUFFER`]; the buffer is cleared so the error is
    /// reported once and the stream can stop cleanly.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, SseDecodeError> {
        self.buffer.extend_from_slice(chunk);
        let events = self.drain_complete();
        if self.buffer.len() > MAX_DECODER_BUFFER {
            self.buffer = Vec::new();
            return Err(SseDecodeError::Overflow);
        }
        Ok(events)
    }

    /// Decodes any buffered remainder (e.g. at stream end).
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseDecodeError> {
        if self.buffer.is_empty() {
            return Ok(Vec::new());
        }
        if self.buffer.len() > MAX_DECODER_BUFFER {
            self.buffer = Vec::new();
            return Err(SseDecodeError::Overflow);
        }
        let block = std::mem::take(&mut self.buffer);
        let mut events = Vec::new();
        emit_block(&block, &mut events);
        Ok(events)
    }

    fn drain_complete(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        while let Some((idx, len)) = find_terminator(&self.buffer) {
            let block: Vec<u8> = self.buffer.drain(..idx + len).collect();
            emit_block(&block[..idx], &mut events);
        }
        events
    }
}

/// Finds a blank-line terminator, returning (end-of-block offset, terminator length).
fn find_terminator(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        if buf[i] == b'\n' {
            if buf.get(i + 1) == Some(&b'\n') {
                return Some((i, 2));
            }
            if buf.get(i + 1) == Some(&b'\r') && buf.get(i + 2) == Some(&b'\n') {
                return Some((i, 3));
            }
        }
    }
    None
}

/// Comment-only blocks and blank heartbeats decode to an event with no
/// name and no data; emitting them makes consumers parse an empty
/// payload. Blocks that name an event or carry data lines still emit.
fn emit_block(block: &[u8], events: &mut Vec<SseEvent>) {
    let event = parse_block(block);
    if event.data.is_empty() && event.event.is_empty() {
        return;
    }
    events.push(event);
}

fn parse_block(block: &[u8]) -> SseEvent {
    let text = String::from_utf8_lossy(block);
    let mut event = String::new();
    let mut data_lines: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim().to_owned();
        } else if let Some(value) = line.strip_prefix("data:") {
            data_lines.push(value.strip_prefix(' ').unwrap_or(value));
        }
        // `id:`, `retry:` and comment lines are irrelevant here.
    }
    SseEvent {
        event,
        data: data_lines.join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_single_event() {
        let mut dec = SseDecoder::new();
        let events = dec
            .push(b"event: message_start\ndata: {\"a\":1}\n\n")
            .expect("push");
        assert_eq!(
            events,
            vec![SseEvent {
                event: "message_start".into(),
                data: "{\"a\":1}".into(),
            }]
        );
    }

    #[test]
    fn comment_only_and_blank_blocks_are_not_events() {
        // Proxy keepalives (`: ping`) and blank heartbeat blocks carry
        // nothing; emitting them has consumers parse an empty payload.
        let mut dec = SseDecoder::new();
        let events = dec
            .push(b": keepalive\n\n\n\nevent: x\ndata: {\"a\":1}\n\n")
            .expect("push");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "x");

        // A bare `data:` line with an empty value is equally empty.
        let mut dec = SseDecoder::new();
        let events = dec.push(b"data:\n\n").expect("push");
        assert!(events.is_empty());
    }

    #[test]
    fn finish_of_empty_buffer() {
        let mut dec = SseDecoder::new();
        dec.push(b": comment\n\n").expect("push");
        assert!(dec.finish().expect("finish").is_empty());
    }

    #[test]
    fn decodes_across_chunk_boundaries() {
        let mut dec = SseDecoder::new();
        assert!(
            dec.push(b"event: ping\ndata: {\"ty")
                .expect("push")
                .is_empty()
        );
        let events = dec.push(b"pe\":\"ping\"}\n\n").expect("push");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "ping");
        assert_eq!(events[0].data, "{\"type\":\"ping\"}");
    }

    #[test]
    fn decodes_multi_line_data_and_crlf() {
        let mut dec = SseDecoder::new();
        let events = dec
            .push(b"event: x\r\ndata: line1\r\ndata: line2\r\n\r\n")
            .expect("push");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn finish_flushes_partial_block() {
        let mut dec = SseDecoder::new();
        dec.push(b"event: done\ndata: 1\n").expect("push");
        let events = dec.finish().expect("finish");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "1");
    }

    #[test]
    fn oversized_unterminated_chunk_errors_and_recovers() {
        // Regression: a producer never terminating a block grew the
        // buffer without bound; past the cap the decoder must report
        // the malformed stream through the push/finish API so adapters
        // turn it into a protocol error.
        let mut dec = SseDecoder::new();
        let oversized = vec![b'x'; MAX_DECODER_BUFFER + 1];
        assert_eq!(dec.push(&oversized), Err(SseDecodeError::Overflow));
        let remaining = vec![b'y'; MAX_DECODER_BUFFER + 1];
        assert_eq!(dec.push(&remaining[..8]), Ok(vec![]));

        let mut dec = SseDecoder::new();
        dec.push(b"event: done\ndata: ").expect("push");
        let oversized = vec![b'x'; MAX_DECODER_BUFFER];
        assert_eq!(dec.push(&oversized), Err(SseDecodeError::Overflow));

        // A complete event arriving within the cap is unharmed.
        let mut dec = SseDecoder::new();
        let mut big = b"data: ".to_vec();
        big.resize(MAX_DECODER_BUFFER, b'd');
        assert!(dec.push(&big).expect("push").is_empty());
        let events = dec.push(b"\n\n").expect("push");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data.len(), MAX_DECODER_BUFFER - "data: ".len());
    }

    #[test]
    fn oversized_finish_errors() {
        let mut dec = SseDecoder::new();
        let oversized = vec![b'x'; MAX_DECODER_BUFFER + 1];
        assert_eq!(dec.push(&oversized), Err(SseDecodeError::Overflow));
        // After the error the buffer was cleared; finish is empty.
        assert!(dec.finish().expect("finish").is_empty());
    }
}
