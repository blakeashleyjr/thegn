//! One pane's way to the PTY: the stream's sender once the attach has
//! completed, and a [`PendingQueue`] until then.
//!
//! **Typed-input freshness is the client library's.** While a stream reconnects, the
//! library's own queue holds what it is handed with the moment it was typed;
//! when the connection is back it sends what is still fresh, drops the rest
//! (older than three seconds) and says so once, as a `Notice` with the code
//! `input_dropped` (the live driver words it). This channel therefore holds
//! nothing during a reconnect and has no staleness policy of its own: a second
//! one would drop input twice and tell the user twice. Paste and resize remain
//! transient across reconnects. What this channel adds
//! is the stretch the library cannot cover, between asking for an attach and
//! having a stream to send on: input and resizes typed then are parked here
//! and replayed in order when the stream is up. A reconnect sends no resize of
//! its own: the geometry the client library re-attaches with is the one the
//! pane last asked for.
//!
//! Generic over the transmitter so the whole "input typed before the attach
//! finished" story is a plain unit test with a recording transmitter; the live
//! driver instantiates it with the client's `StreamSender`.

use thegn_client::platform::monotonic_ms;
use thegn_client::{ClientError, StreamSender};

use super::PaneId;
use super::pending::{Pending, PendingQueue};

/// What can be sent on an attached pane.
pub trait PaneTx {
    /// Queue keystrokes or pasted bytes for the PTY.
    fn send_input(&self, bytes: Vec<u8>) -> Result<(), ClientError>;
    /// Queue typed bytes with the time they were entered.
    fn send_input_at(&self, bytes: Vec<u8>, _typed_at_ms: u64) -> Result<(), ClientError> {
        self.send_input(bytes)
    }
    /// Queue a paste frame, which the sender never replays after reconnect.
    fn send_paste(&self, text: String) -> Result<(), ClientError> {
        self.send_input(text.into_bytes())
    }
    /// Queue a PTY resize.
    fn resize(&self, rows: u16, cols: u16) -> Result<(), ClientError>;
}

impl PaneTx for StreamSender {
    fn send_input(&self, bytes: Vec<u8>) -> Result<(), ClientError> {
        StreamSender::send_input(self, bytes)
    }
    fn send_input_at(&self, bytes: Vec<u8>, typed_at_ms: u64) -> Result<(), ClientError> {
        StreamSender::send_input_at(self, bytes, typed_at_ms)
    }
    fn send_paste(&self, text: String) -> Result<(), ClientError> {
        StreamSender::send_paste(self, text)
    }
    fn resize(&self, rows: u16, cols: u16) -> Result<(), ClientError> {
        StreamSender::resize(self, rows, cols)
    }
}

/// The user-visible outcome of one send: `Some(text)` is a notice for the
/// status bar (a refusal or a loss the user should know about).
pub type Notice = Option<String>;

/// See the module docs.
#[derive(Debug)]
pub struct PaneChannel<T> {
    /// Observers never send: what the app would not have sent is refused.
    interactive: bool,
    tx: Option<T>,
    pending: PendingQueue,
    /// The geometry the pane last asked for (sent or parked).
    last_resize: Option<(u16, u16)>,
}

impl<T: PaneTx> PaneChannel<T> {
    /// A channel for an attach that is `interactive` or an observer.
    pub fn new(interactive: bool) -> Self {
        Self {
            interactive,
            tx: None,
            pending: PendingQueue::default(),
            last_resize: None,
        }
    }

    /// Whether the attach has completed.
    pub fn connected(&self) -> bool {
        self.tx.is_some()
    }

    /// Bytes of input waiting for the attach.
    pub fn pending_input(&self) -> usize {
        self.pending.input_len()
    }

    /// Send input now, or park it until the attach completes. After a
    /// reconnect the client library holds it (and drops it if stale).
    pub fn input(&mut self, pane: PaneId, bytes: Vec<u8>) -> Notice {
        self.input_at(pane, bytes, monotonic_ms())
    }

    /// Send or park typed input while preserving its original age.
    pub fn input_at(&mut self, pane: PaneId, bytes: Vec<u8>, typed_at_ms: u64) -> Notice {
        match &self.tx {
            Some(tx) => report(pane, tx.send_input_at(bytes, typed_at_ms)),
            None if self.interactive => {
                self.pending.input_at(bytes, typed_at_ms);
                self.overflow(pane)
            }
            None => {
                log::debug!("pane {pane}: observer; input not sent");
                None
            }
        }
    }

    /// Send paste now or park it for the initial attach. Paste is not typed
    /// input and is never queued for reconnect replay.
    pub fn paste(&mut self, pane: PaneId, text: String) -> Notice {
        match &self.tx {
            Some(tx) => report(pane, tx.send_paste(text)),
            None if self.interactive => {
                self.pending.paste(text);
                self.overflow(pane)
            }
            None => None,
        }
    }

    /// The PTY geometry the pane last asked for, whether or not the daemon has
    /// it yet. A snapshot that arrives after the request describes a screen
    /// the PTY is about to leave: the local emulator follows this instead.
    pub fn wanted_size(&self) -> Option<(u16, u16)> {
        self.last_resize
    }

    /// Send a resize now, or park it (the latest wins) until the attach
    /// completes.
    pub fn resize(&mut self, pane: PaneId, rows: u16, cols: u16) -> Notice {
        if self.interactive {
            self.last_resize = Some((rows, cols));
        }
        match &self.tx {
            Some(tx) => report(pane, tx.resize(rows, cols)),
            None if self.interactive => {
                self.pending.resize(rows, cols);
                None
            }
            None => {
                log::debug!("pane {pane}: observer; resize not sent");
                None
            }
        }
    }

    /// The attach completed: install `tx` and replay everything parked, in
    /// order. Returns the notices the replay produced.
    pub fn connect(&mut self, pane: PaneId, tx: T) -> Vec<String> {
        let mut notes = Vec::new();
        notes.extend(self.overflow(pane));
        for p in self.pending.drain() {
            let r = match p {
                Pending::Input { bytes, typed_at_ms } => {
                    if monotonic_ms().saturating_sub(typed_at_ms) > 3_000 {
                        notes.push(format!(
                            "pane {pane}: discarded stale typed input while attaching"
                        ));
                        continue;
                    }
                    tx.send_input_at(bytes, typed_at_ms)
                }
                Pending::Paste(text) => tx.send_paste(text),
                Pending::Resize { rows, cols } => tx.resize(rows, cols),
            };
            notes.extend(report(pane, r));
        }
        self.tx = Some(tx);
        notes
    }

    /// The attach failed or ended before anything could be sent: what was
    /// parked is gone, and the user is told.
    pub fn discard(&mut self, pane: PaneId) -> Notice {
        let lost = self.pending.input_len();
        self.pending.drain();
        (lost > 0).then(|| {
            format!("pane {pane}: the attach failed; {lost} bytes of typed input were discarded")
        })
    }

    fn overflow(&mut self, pane: PaneId) -> Notice {
        let n = self.pending.take_dropped();
        (n > 0)
            .then(|| format!("pane {pane}: still attaching; {n} bytes of typed input were dropped"))
    }
}

fn report(pane: PaneId, r: Result<(), ClientError>) -> Notice {
    match r {
        Ok(()) => None,
        // The daemon refuses input on an observer; the client says so without
        // queueing. A notice, never a failure of the pane.
        Err(ClientError::ReadOnly) => Some(format!(
            "pane {pane} is read-only (observer): input and resize are not sent"
        )),
        Err(e) => {
            log::warn!("pane {pane}: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Debug, PartialEq, Eq)]
    enum Sent {
        Input(Vec<u8>),
        Paste(Vec<u8>),
        Resize(u16, u16),
    }

    #[derive(Clone, Default)]
    struct Rec(Rc<RefCell<Vec<Sent>>>);
    impl PaneTx for Rec {
        fn send_input(&self, bytes: Vec<u8>) -> Result<(), ClientError> {
            self.0.borrow_mut().push(Sent::Input(bytes));
            Ok(())
        }
        fn send_paste(&self, text: String) -> Result<(), ClientError> {
            self.0.borrow_mut().push(Sent::Paste(text.into_bytes()));
            Ok(())
        }
        fn resize(&self, rows: u16, cols: u16) -> Result<(), ClientError> {
            self.0.borrow_mut().push(Sent::Resize(rows, cols));
            Ok(())
        }
    }

    struct Refusing;
    impl PaneTx for Refusing {
        fn send_input(&self, _: Vec<u8>) -> Result<(), ClientError> {
            Err(ClientError::ReadOnly)
        }
        fn resize(&self, _: u16, _: u16) -> Result<(), ClientError> {
            Err(ClientError::ReadOnly)
        }
    }

    #[test]
    fn input_and_resizes_before_the_attach_are_replayed_in_order_with_the_latest_size() {
        let rec = Rec::default();
        let mut ch = PaneChannel::<Rec>::new(true);
        assert_eq!(ch.input(1, b"l".to_vec()), None);
        assert_eq!(ch.resize(1, 24, 80), None);
        assert_eq!(ch.input(1, b"s\r".to_vec()), None);
        assert_eq!(ch.resize(1, 30, 100), None);
        assert!(!ch.connected());
        assert!(ch.connect(1, rec.clone()).is_empty());
        assert!(ch.connected());
        assert_eq!(
            *rec.0.borrow(),
            vec![Sent::Input(b"ls\r".to_vec()), Sent::Resize(30, 100)]
        );
        // After the attach, sends go straight through.
        ch.input(1, b"x".to_vec());
        ch.resize(1, 31, 101);
        assert_eq!(rec.0.borrow().len(), 4);
        assert_eq!(ch.pending_input(), 0);
    }

    #[test]
    fn the_wanted_size_is_remembered_whether_parked_or_sent() {
        let mut ch = PaneChannel::<Rec>::new(true);
        assert_eq!(ch.wanted_size(), None);
        ch.resize(1, 24, 80);
        ch.resize(1, 30, 100);
        assert_eq!(ch.wanted_size(), Some((30, 100)));
        ch.connect(1, Rec::default());
        ch.resize(1, 40, 120);
        assert_eq!(ch.wanted_size(), Some((40, 120)));
        let mut obs = PaneChannel::<Rec>::new(false);
        obs.resize(1, 9, 9);
        assert_eq!(obs.wanted_size(), None, "an observer never asks for a size");
    }

    #[test]
    fn an_overflowing_queue_says_so_once() {
        let rec = Rec::default();
        let mut ch = PaneChannel::<Rec>::new(true);
        assert_eq!(
            ch.input(3, vec![b'a'; super::super::pending::MAX_PENDING_INPUT]),
            None
        );
        let n = ch.input(3, vec![b'b'; 7]).expect("a notice");
        assert!(n.contains("pane 3") && n.contains("7 bytes"), "{n}");
        assert_eq!(ch.input(3, Vec::new()), None);
        assert!(ch.connect(3, rec).is_empty());
    }

    #[test]
    fn a_failed_attach_reports_what_it_discarded() {
        let mut ch = PaneChannel::<Rec>::new(true);
        ch.input(2, b"hello".to_vec());
        let n = ch.discard(2).expect("a notice");
        assert!(n.contains("5 bytes"), "{n}");
        assert_eq!(ch.discard(2), None);
        assert_eq!(ch.pending_input(), 0);
    }

    #[test]
    fn an_observer_parks_nothing() {
        let mut ch = PaneChannel::<Rec>::new(false);
        assert_eq!(ch.input(1, b"x".to_vec()), None);
        assert_eq!(ch.resize(1, 10, 10), None);
        assert_eq!(ch.pending_input(), 0);
        assert!(ch.connect(1, Rec::default()).is_empty());
    }

    #[test]
    fn initial_attach_drops_stale_typed_input_but_delivers_paste_as_paste() {
        let rec = Rec::default();
        let mut ch = PaneChannel::<Rec>::new(true);
        // The clock counts from process start, so input typed at 0 is only
        // stale once the process is older than the 3 s window.
        while monotonic_ms() <= 3_000 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        ch.input_at(1, b"stale".to_vec(), 0);
        ch.paste(1, "clipboard".into());
        let notes = ch.connect(1, rec.clone());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("stale typed input"));
        assert_eq!(*rec.0.borrow(), vec![Sent::Paste(b"clipboard".to_vec())]);
    }

    #[test]
    fn a_read_only_refusal_is_a_notice_not_a_failure() {
        let mut ch = PaneChannel::<Refusing>::new(true);
        ch.input(5, b"x".to_vec());
        let notes = ch.connect(5, Refusing);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("read-only"));
        let n = ch.input(5, b"y".to_vec()).expect("notice");
        assert!(n.contains("pane 5"));
    }

    #[test]
    fn once_attached_the_channel_holds_nothing_and_remembers_the_geometry() {
        // What a reconnect needs is the client library's queue, not this one:
        // after the attach the channel sends straight through and keeps no
        // copy, so there is exactly one place input can be dropped as stale.
        let rec = Rec::default();
        let mut ch = PaneChannel::<Rec>::new(true);
        ch.connect(1, rec.clone());
        ch.resize(1, 30, 100);
        assert_eq!(ch.input(1, b"typed".to_vec()), None);
        assert_eq!(
            *rec.0.borrow(),
            vec![Sent::Resize(30, 100), Sent::Input(b"typed".to_vec())]
        );
        assert_eq!(
            ch.pending_input(),
            0,
            "nothing is parked once the stream is up"
        );
        assert_eq!(ch.wanted_size(), Some((30, 100)));
    }
}
