//! Optional run history. Not on the prune hot path; journaling is
//! opt-in around the runtime. Kept for completeness with unit tests.

use std::collections::VecDeque;

pub struct History {
    entries: VecDeque<String>,
    maxlen: usize,
}

impl History {
    pub fn new(maxlen: usize) -> Self {
        Self { entries: VecDeque::new(), maxlen }
    }

    pub fn note(&mut self, line: &str) {
        self.entries.push_back(line.to_owned());
        if self.entries.len() > self.maxlen {
            self.entries.pop_front();
        }
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.entries.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_maxlen() {
        let mut history = History::new(2);
        history.note("a");
        history.note("b");
        history.note("c");
        assert_eq!(history.snapshot(), vec!["b", "c"]);
    }
}
