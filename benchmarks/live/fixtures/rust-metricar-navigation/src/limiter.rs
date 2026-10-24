//! Optional rate limiter. Not on the pipeline hot path; callers opt in
//! around the runtime, never inside module boundaries. Kept here with
//! unit tests for completeness.

use std::collections::VecDeque;

pub struct SlidingWindowLimiter {
    window: std::time::Duration,
    hits: VecDeque<std::time::Instant>,
    limit: usize,
}

impl SlidingWindowLimiter {
    pub fn new(limit: usize, window: std::time::Duration) -> Self {
        Self { window, hits: VecDeque::new(), limit }
    }

    pub fn admit(&mut self, now: std::time::Instant) -> bool {
        while let Some(front) = self.hits.front() {
            if now.duration_since(*front) > self.window {
                self.hits.pop_front();
                continue;
            }
            break;
        }
        if self.hits.len() >= self.limit {
            return false;
        }
        self.hits.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_limit_in_window() {
        let now = std::time::Instant::now();
        let mut limiter = SlidingWindowLimiter::new(2, std::time::Duration::from_secs(1));
        assert!(limiter.admit(now));
        assert!(limiter.admit(now));
        assert!(!limiter.admit(now));
    }
}
