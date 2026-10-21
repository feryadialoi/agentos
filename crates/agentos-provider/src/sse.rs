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
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(chunk);
        self.drain_complete()
    }

    /// Decodes any buffered remainder (e.g. at stream end).
    pub fn finish(&mut self) -> Vec<SseEvent> {
        if self.buffer.is_empty() {
            return Vec::new();
        }
        let block = std::mem::take(&mut self.buffer);
        vec![parse_block(&block)]
    }

    fn drain_complete(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        while let Some((idx, len)) = find_terminator(&self.buffer) {
            let block: Vec<u8> = self.buffer.drain(..idx + len).collect();
            events.push(parse_block(&block[..idx]));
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
        let events = dec.push(b"event: message_start\ndata: {\"a\":1}\n\n");
        assert_eq!(
            events,
            vec![SseEvent {
                event: "message_start".into(),
                data: "{\"a\":1}".into(),
            }]
        );
    }

    #[test]
    fn decodes_across_chunk_boundaries() {
        let mut dec = SseDecoder::new();
        assert!(dec.push(b"event: ping\ndata: {\"ty").is_empty());
        let events = dec.push(b"pe\":\"ping\"}\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "ping");
        assert_eq!(events[0].data, "{\"type\":\"ping\"}");
    }

    #[test]
    fn decodes_multi_line_data_and_crlf() {
        let mut dec = SseDecoder::new();
        let events = dec.push(b"event: x\r\ndata: line1\r\ndata: line2\r\n\r\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn finish_flushes_partial_block() {
        let mut dec = SseDecoder::new();
        dec.push(b"event: done\ndata: 1\n");
        let events = dec.finish();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "1");
    }
}
