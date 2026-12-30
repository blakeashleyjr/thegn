//! The system clipboard, kept off the event loop.
//!
//! Reading the clipboard can block: on X11 it is a selection round-trip to
//! another client with no upper bound. So a read is a request to a worker
//! thread (`thegn-gui-clip`) that answers with a user event, and the loop
//! only ever waits on its own deadline for it ([`ClipboardGate`]). A request
//! the worker is too slow to answer is abandoned with a notice; its late
//! answer, if it ever comes, is recognised by its id and dropped.
//!
//! Writes (a user copy, or an allowed OSC 52 store) go through the same
//! worker, which keeps one clipboard handle alive: on X11 the owner of the
//! selection must outlive the write or the content disappears. Android uses
//! the same worker over its own system clipboard (`android`).

use std::time::Duration;

use thegn_gfx::pacing::Instant;

#[cfg(target_os = "android")]
pub mod android;

/// How long the user waits for a clipboard read before it is abandoned.
pub const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Bookkeeping for the one clipboard read that may be in flight.
#[derive(Debug, Default)]
pub struct ClipboardGate {
    next_id: u64,
    outstanding: Option<(u64, Instant)>,
}

/// What [`ClipboardGate::begin`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Begin {
    /// Send a read request tagged with this id.
    Send(u64),
    /// A read is still pending and not yet overdue: ignore this one.
    Busy,
}

impl ClipboardGate {
    /// Start a read at `now`.
    pub fn begin(&mut self, now: Instant) -> Begin {
        if self
            .outstanding
            .is_some_and(|(_, at)| now < at + READ_TIMEOUT)
        {
            return Begin::Busy;
        }
        self.next_id += 1;
        self.outstanding = Some((self.next_id, now));
        Begin::Send(self.next_id)
    }

    /// An answer for request `id` arrived. `true` when it is the one being
    /// waited for (and so should be delivered); a late answer for an
    /// abandoned request is not.
    pub fn finish(&mut self, id: u64) -> bool {
        if self.outstanding.is_some_and(|(cur, _)| cur == id) {
            self.outstanding = None;
            true
        } else {
            false
        }
    }

    /// When the pending read becomes overdue, while one is pending.
    pub fn deadline(&self) -> Option<Instant> {
        self.outstanding.map(|(_, at)| at + READ_TIMEOUT)
    }

    /// Abandon an overdue read; `true` once, when it was.
    pub fn expire(&mut self, now: Instant) -> bool {
        if self.deadline().is_some_and(|d| now >= d) {
            self.outstanding = None;
            true
        } else {
            false
        }
    }
}

/// The error notice for a write that never reached a live clipboard worker
/// (`written` is whether the worker accepted it); `None` when it was queued
/// and the worker will post the outcome itself.
#[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
pub fn write_dispatch_notice(written: bool) -> Option<String> {
    (!written).then(|| write_notice(Err("clipboard unavailable".into()), 0))
}

/// The notice for a finished clipboard write: success is only reported once
/// the write has happened.
#[cfg(not(target_os = "ios"))]
pub fn write_notice(result: Result<(), String>, chars: usize) -> String {
    match result {
        Ok(()) => format!("copied {chars} characters"),
        Err(e) => format!("copy failed: {e}"),
    }
}

#[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
pub use native::ClipThread;

#[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
mod native {
    use std::sync::mpsc;

    #[cfg(not(target_os = "android"))]
    use arboard::Clipboard as Board;
    use winit::event_loop::EventLoopProxy;

    use super::super::UserEvent;
    #[cfg(target_os = "android")]
    use super::android::Board;

    enum Cmd {
        Read(u64),
        Write(String),
    }

    /// The `thegn-gui-clip` worker.
    pub struct ClipThread {
        tx: mpsc::Sender<Cmd>,
    }

    impl ClipThread {
        /// Start the worker; answers are posted to `proxy` as user events.
        pub fn spawn(proxy: EventLoopProxy<UserEvent>) -> std::io::Result<Self> {
            let (tx, rx) = mpsc::channel::<Cmd>();
            std::thread::Builder::new()
                .name("thegn-gui-clip".into())
                .spawn(move || {
                    let mut board: Option<Board> = None;
                    while let Ok(cmd) = rx.recv() {
                        if board.is_none() {
                            board = Board::new().ok();
                        }
                        let Some(cb) = board.as_mut() else {
                            let why = "clipboard unavailable".to_string();
                            let ev = match cmd {
                                Cmd::Read(id) => UserEvent::Paste {
                                    id,
                                    result: Err(why),
                                },
                                Cmd::Write(_) => {
                                    UserEvent::Notice(super::write_notice(Err(why), 0))
                                }
                            };
                            // best-effort: the loop is gone only while exiting.
                            let _ = proxy.send_event(ev);
                            continue;
                        };
                        let ev = match cmd {
                            Cmd::Read(id) => UserEvent::Paste {
                                id,
                                result: cb.get_text().map_err(|e| e.to_string()),
                            },
                            Cmd::Write(text) => {
                                let chars = text.chars().count();
                                UserEvent::Notice(super::write_notice(
                                    cb.set_text(text).map_err(|e| e.to_string()),
                                    chars,
                                ))
                            }
                        };
                        // best-effort: the loop is gone only while exiting.
                        let _ = proxy.send_event(ev);
                    }
                })?;
            Ok(Self { tx })
        }

        /// Ask for the clipboard's text; the answer is [`UserEvent::Paste`].
        pub fn read(&self, id: u64) {
            if self.tx.send(Cmd::Read(id)).is_err() {
                log::warn!("the clipboard worker is gone; read dropped");
            }
        }

        /// Set the clipboard's text. `false` when the worker is gone and the
        /// write was dropped; otherwise the worker posts the outcome notice.
        pub fn write(&self, text: String) -> bool {
            let sent = self.tx.send(Cmd::Write(text)).is_ok();
            if !sent {
                log::warn!("the clipboard worker is gone; write dropped");
            }
            sent
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_dead_worker_is_an_error_notice() {
        assert_eq!(write_dispatch_notice(true), None);
        assert_eq!(
            write_dispatch_notice(false).as_deref(),
            Some("copy failed: clipboard unavailable")
        );
    }

    #[test]
    fn write_notice_reports_failure_as_an_error() {
        assert_eq!(write_notice(Ok(()), 3), "copied 3 characters");
        assert_eq!(
            write_notice(Err("clipboard unavailable".into()), 0),
            "copy failed: clipboard unavailable"
        );
    }

    #[test]
    fn one_read_at_a_time_and_a_stuck_one_is_abandoned_by_its_deadline() {
        let mut g = ClipboardGate::default();
        let t0 = Instant::now();
        assert_eq!(g.deadline(), None, "no timer without a request");
        let Begin::Send(a) = g.begin(t0) else {
            panic!("first read must be sent")
        };
        assert_eq!(g.begin(t0 + Duration::from_millis(500)), Begin::Busy);
        assert_eq!(g.deadline(), Some(t0 + READ_TIMEOUT));
        assert!(!g.expire(t0 + Duration::from_secs(1)));
        assert!(g.expire(t0 + READ_TIMEOUT));
        assert!(!g.expire(t0 + READ_TIMEOUT), "expires once");
        assert_eq!(g.deadline(), None);
        // The stuck worker answers late: dropped. The new request's answer is not.
        let Begin::Send(b) = g.begin(t0 + Duration::from_secs(3)) else {
            panic!("retry after expiry")
        };
        assert_ne!(a, b);
        assert!(!g.finish(a), "a late answer for an abandoned read");
        assert!(g.finish(b));
        assert!(!g.finish(b), "delivered once");
    }

    #[test]
    fn an_answered_read_frees_the_gate() {
        let mut g = ClipboardGate::default();
        let t0 = Instant::now();
        let Begin::Send(a) = g.begin(t0) else {
            panic!()
        };
        assert!(g.finish(a));
        assert!(matches!(g.begin(t0), Begin::Send(_)));
    }
}
