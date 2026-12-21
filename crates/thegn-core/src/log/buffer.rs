use crate::log::parser::{ParsedLog, parse_log};
use std::collections::VecDeque;

/// A bounded ring buffer for logs to ensure strictly bounded memory growth.
pub struct LogBuffer {
    buffer: VecDeque<ParsedLog>,
    capacity: usize,
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            buffer: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn push(&mut self, line: &str) {
        self.push_parsed(parse_log(line));
    }

    /// Append `log`, evicting the oldest entry when full. A zero-capacity
    /// buffer keeps nothing (it must never grow past its capacity).
    pub fn push_parsed(&mut self, log: ParsedLog) {
        if self.capacity == 0 {
            return;
        }
        while self.buffer.len() >= self.capacity {
            self.buffer.pop_front();
        }
        self.buffer.push_back(log);
    }

    pub fn iter(&self) -> impl Iterator<Item = &ParsedLog> {
        self.buffer.iter()
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_oldest_at_capacity() {
        let mut b = LogBuffer::new(2);
        for line in ["a", "b", "c"] {
            b.push(line);
        }
        assert_eq!(b.len(), 2);
        let kept: Vec<&str> = b.iter().map(|l| l.original.as_str()).collect();
        assert_eq!(kept, vec!["b", "c"]);
    }

    /// Capacity 0 used to evict nothing after the first push and grow without
    /// bound, breaking the "strictly bounded" contract.
    #[test]
    fn zero_capacity_stays_empty() {
        let mut b = LogBuffer::new(0);
        for _ in 0..10 {
            b.push("line");
        }
        assert!(b.is_empty());
    }
}
