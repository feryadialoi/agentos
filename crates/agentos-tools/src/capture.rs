//! Bounded capture of a command's output that keeps its start and its end.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::io::{AsyncRead, AsyncReadExt as _};

/// Output kept so far. Clones share it, so it can be read while, or after,
/// the command is still printing.
#[derive(Clone)]
pub(crate) struct Capture(Arc<Mutex<Kept>>);

struct Kept {
    /// The first quarter of the limit: what was started, with which settings.
    start: Vec<u8>,
    /// The last three quarters: where a compiler or a test names the error.
    end: VecDeque<u8>,
    max_start: usize,
    max_end: usize,
    left_out: u64,
}

impl Capture {
    pub(crate) fn new(max_bytes: usize) -> Self {
        let max_start = max_bytes / 4;
        Self(Arc::new(Mutex::new(Kept {
            start: Vec::new(),
            end: VecDeque::new(),
            max_start,
            max_end: max_bytes - max_start,
            left_out: 0,
        })))
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads to the end, also past the limit: a command whose output nobody
    /// reads any more is killed by the next thing it prints.
    pub(crate) async fn read_all(&self, mut from: impl AsyncRead + Unpin) -> std::io::Result<()> {
        let mut chunk = vec![0; 16 * 1024];
        loop {
            let read = from.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            self.kept().push(&chunk[..read]);
        }
    }

    pub(crate) fn is_cut(&self) -> bool {
        self.kept().left_out > 0
    }

    /// The text, with a line that says how much is missing where it is cut.
    pub(crate) fn text(&self) -> String {
        let kept = self.kept();
        let (a, b) = kept.end.as_slices();
        if kept.left_out == 0 {
            return String::from_utf8_lossy(&[&kept.start, a, b].concat()).into_owned();
        }
        format!(
            "{}\n[output truncated: {} bytes left out here]\n{}",
            String::from_utf8_lossy(&kept.start),
            kept.left_out,
            String::from_utf8_lossy(&[a, b].concat())
        )
    }
}

impl Kept {
    fn push(&mut self, bytes: &[u8]) {
        let room = self.max_start - self.start.len();
        let (start, rest) = bytes.split_at(room.min(bytes.len()));
        self.start.extend_from_slice(start);
        self.end.extend(rest);
        let over = self.end.len().saturating_sub(self.max_end);
        self.end.drain(..over);
        self.left_out += over as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: coding-harness.R-005
    #[test]
    fn it_keeps_a_quarter_from_the_start_and_the_rest_from_the_end() {
        let digits: Vec<u8> = (0..100).map(|n| b'0' + n % 10).collect();
        for size in [1, 7, 100] {
            let capture = Capture::new(8);
            for piece in digits.chunks(size) {
                capture.kept().push(piece);
            }
            assert!(capture.is_cut());
            assert_eq!(
                capture.text(),
                "01\n[output truncated: 92 bytes left out here]\n456789",
                "in pieces of {size}"
            );
        }
        let whole = Capture::new(100);
        whole.kept().push(&digits);
        assert!(!whole.is_cut());
        assert_eq!(whole.text().as_bytes(), digits);
    }
}
