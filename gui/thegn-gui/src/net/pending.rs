//! Per-pane commands held back while an attach is still in flight.
//!
//! Between `Open`/`Attach` and the moment the stream's sender exists, a user
//! can already be typing and the layout can already have settled on a final
//! size. Dropping either is a bug the user feels (the first keystrokes after
//! opening a shell vanish; the PTY keeps a stale size until the next resize),
//! so the driver parks them here and replays them, in order, the instant the
//! attach completes.
//!
//! - Typed input is kept in order with its timestamp, adjacent chunks merged, up to
//!   [`MAX_PENDING_INPUT`] bytes; what does not fit is dropped from the TAIL
//!   (the oldest keystrokes are the ones the user meant first) and counted so
//!   the driver can say so.
//! - A resize replaces any earlier resize: only the latest geometry matters.
//!   It keeps its place relative to the input typed after it.

use std::collections::VecDeque;
use thegn_client::platform::input_clock_ms;

/// Typed input kept per pane while attaching (64 KiB).
pub const MAX_PENDING_INPUT: usize = 64 * 1024;

/// One parked command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    /// Bytes for the PTY.
    Input { bytes: Vec<u8>, typed_at_ms: u64 },
    /// Paste text; delivered only on the initial attach, never reconnect.
    Paste(String),
    /// The PTY geometry the pane wants.
    Resize {
        /// Rows.
        rows: u16,
        /// Columns.
        cols: u16,
    },
}

/// The bounded queue. See the module docs.
#[derive(Debug, Default)]
pub struct PendingQueue {
    items: VecDeque<Pending>,
    input_bytes: usize,
    dropped: usize,
}

impl PendingQueue {
    /// Park input. Bytes beyond the bound are dropped (and counted).
    pub fn input(&mut self, bytes: Vec<u8>) {
        self.input_at(bytes, input_clock_ms());
    }

    /// Park typed input while preserving the original input-clock timestamp.
    pub fn input_at(&mut self, mut bytes: Vec<u8>, typed_at_ms: u64) {
        let room = MAX_PENDING_INPUT - self.input_bytes;
        if bytes.len() > room {
            self.dropped += bytes.len() - room;
            bytes.truncate(room);
        }
        if bytes.is_empty() {
            return;
        }
        self.input_bytes += bytes.len();
        match self.items.back_mut() {
            Some(Pending::Input { bytes: tail, .. }) => tail.extend_from_slice(&bytes),
            _ => self.items.push_back(Pending::Input { bytes, typed_at_ms }),
        }
    }

    /// Park a paste as a distinct transient command.
    pub fn paste(&mut self, text: String) {
        self.items.push_back(Pending::Paste(text));
    }

    /// Park a resize; the latest one wins.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.items.retain(|p| !matches!(p, Pending::Resize { .. }));
        // Dropping the old resize can leave two input chunks side by side.
        let mut merged: VecDeque<Pending> = VecDeque::with_capacity(self.items.len() + 1);
        for p in self.items.drain(..) {
            match (merged.back_mut(), p) {
                (Some(Pending::Input { bytes: tail, .. }), Pending::Input { bytes: more, .. }) => {
                    tail.extend_from_slice(&more)
                }
                (_, p) => merged.push_back(p),
            }
        }
        self.items = merged;
        self.items.push_back(Pending::Resize { rows, cols });
    }

    /// Take everything, oldest first.
    pub fn drain(&mut self) -> Vec<Pending> {
        self.input_bytes = 0;
        self.items.drain(..).collect()
    }

    /// Bytes of input held.
    pub fn input_len(&self) -> usize {
        self.input_bytes
    }

    /// Whether nothing is parked.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Bytes dropped for lack of room since the last call.
    pub fn take_dropped(&mut self) -> usize {
        std::mem::take(&mut self.dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_keeps_its_order_and_adjacent_chunks_merge() {
        let mut q = PendingQueue::default();
        q.input_at(b"ls".to_vec(), 1);
        q.input_at(b" -l\r".to_vec(), 2);
        assert_eq!(
            q.drain(),
            vec![Pending::Input {
                bytes: b"ls -l\r".to_vec(),
                typed_at_ms: 1
            }]
        );
        assert!(q.is_empty() && q.input_len() == 0);
    }

    #[test]
    fn the_latest_resize_wins_and_keeps_its_place_after_the_input_typed_before_it() {
        let mut q = PendingQueue::default();
        q.input_at(b"a".to_vec(), 1);
        q.resize(24, 80);
        q.input_at(b"b".to_vec(), 2);
        q.resize(40, 120);
        q.resize(50, 132);
        q.input_at(b"c".to_vec(), 3);
        assert_eq!(
            q.drain(),
            vec![
                Pending::Input {
                    bytes: b"ab".to_vec(),
                    typed_at_ms: 1
                },
                Pending::Resize {
                    rows: 50,
                    cols: 132
                },
                Pending::Input {
                    bytes: b"c".to_vec(),
                    typed_at_ms: 3
                },
            ]
        );
    }

    #[test]
    fn input_is_bounded_and_the_overflow_is_counted_not_silently_lost() {
        let mut q = PendingQueue::default();
        q.input(vec![b'x'; MAX_PENDING_INPUT - 10]);
        q.input(vec![b'y'; 25]);
        assert_eq!(q.input_len(), MAX_PENDING_INPUT);
        assert_eq!(q.take_dropped(), 15);
        assert_eq!(q.take_dropped(), 0, "reported once");
        q.input(b"more".to_vec());
        assert_eq!(q.take_dropped(), 4, "a full queue takes nothing");
        let items = q.drain();
        let total: usize = items
            .iter()
            .map(|p| {
                if let Pending::Input { bytes: b, .. } = p {
                    b.len()
                } else {
                    0
                }
            })
            .sum();
        assert_eq!(total, MAX_PENDING_INPUT);
        // Draining frees the room again.
        q.input(b"ok".to_vec());
        assert_eq!(q.input_len(), 2);
    }

    #[test]
    fn empty_input_parks_nothing() {
        let mut q = PendingQueue::default();
        q.input(Vec::new());
        assert!(q.is_empty());
    }
}
