//! Out-of-band events a frontend reacts to but cannot read from the grid, and
//! the OSC scanner that recovers the ones `alacritty_terminal` never surfaces.
//!
//! The emulator queues them (bounded, see [`EVENT_QUEUE_CAP`]) and the
//! frontend drains the queue with [`PaneEmulator::take_events`]. A frontend
//! that never drains — the TUI host — loses only the oldest events.
//!
//! [`PaneEmulator::take_events`]: crate::emulator::PaneEmulator::take_events

use std::collections::VecDeque;

/// Events kept before the oldest is dropped. A drained-never queue must not
/// grow without bound under a bell flood.
pub const EVENT_QUEUE_CAP: usize = 256;

/// Longest OSC payload the scanner buffers; longer sequences are skipped.
const OSC_MAX: usize = 4096;

/// Which selection OSC 52 targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardKind {
    /// The system clipboard (`c`).
    Clipboard,
    /// The primary selection (`p`, and the legacy `s`/`0`..`7` cut buffers).
    Primary,
}

/// One drained terminal event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermEvent {
    /// OSC 0/2 window title; `None` is a reset to the default title.
    Title(Option<String>),
    /// OSC 1 icon name. `alacritty_terminal` drops it, so the emulator
    /// recovers it from the byte stream itself.
    IconName(String),
    /// BEL (0x07) outside an OSC.
    Bell,
    /// A desktop notification: OSC 9 (`title` is `None`) or
    /// OSC 777 `notify;title;body`. ConEmu's `OSC 9 ; <digit> ; …` private
    /// commands (progress and friends) are not notifications and are skipped.
    Notification { title: Option<String>, body: String },
    /// OSC 52 store: the program asks the frontend to set a clipboard.
    ClipboardStore { kind: ClipboardKind, text: String },
}

/// A bounded FIFO of [`TermEvent`]s.
#[derive(Debug, Default)]
pub struct EventQueue {
    q: VecDeque<TermEvent>,
}

impl EventQueue {
    /// Append, dropping the oldest event when full.
    pub fn push(&mut self, ev: TermEvent) {
        if self.q.len() == EVENT_QUEUE_CAP {
            self.q.pop_front();
        }
        self.q.push_back(ev);
    }

    /// Remove and return every queued event, oldest first.
    pub fn drain(&mut self) -> Vec<TermEvent> {
        self.q.drain(..).collect()
    }
}

/// Scanner state between bytes; chunk boundaries may fall anywhere.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// Saw ESC outside an OSC.
    Esc,
    /// Inside `ESC ]`, collecting the payload.
    Osc,
    /// Saw ESC inside an OSC: `\` ends it, anything else aborts it.
    OscEsc,
    /// An over-long OSC: swallow until its terminator.
    Skip,
    /// ESC inside a skipped OSC.
    SkipEsc,
}

/// Finds OSC 1, 9 and 777 in the raw byte stream. Runs beside the real
/// parser, never instead of it: it only reports, and ignores everything else.
#[derive(Debug, Default)]
pub struct OscScanner {
    state: State,
    buf: Vec<u8>,
}

impl OscScanner {
    /// Scan `bytes`, calling `emit(end, event)` for each recovered event, in
    /// order, where `end` is the offset in `bytes` just past the sequence's
    /// terminator (so the caller can interleave the events with the parser's
    /// own, keeping their relative order).
    pub fn feed(&mut self, bytes: &[u8], mut emit: impl FnMut(usize, TermEvent)) {
        let mut i = 0;
        while i < bytes.len() {
            if self.state == State::Ground {
                // Fast path: nothing to do until the next ESC.
                match bytes[i..].iter().position(|&b| b == 0x1b) {
                    Some(p) => i += p,
                    None => return,
                }
            }
            let b = bytes[i];
            i += 1;
            self.state = match (self.state, b) {
                (State::Ground | State::Esc, 0x1b) => State::Esc,
                (State::Esc, b']') => {
                    self.buf.clear();
                    State::Osc
                }
                (State::Esc, _) => State::Ground,
                (State::Osc, 0x07) | (State::OscEsc, b'\\') => {
                    self.finish(&mut |ev| emit(i, ev));
                    State::Ground
                }
                (State::Osc, 0x1b) => State::OscEsc,
                // CAN and SUB abort a control string.
                (State::Osc | State::Skip, 0x18 | 0x1a) => State::Ground,
                (State::Osc, _) if self.buf.len() >= OSC_MAX => State::Skip,
                (State::Osc, _) => {
                    self.buf.push(b);
                    State::Osc
                }
                // ESC not followed by `\` starts a new escape.
                (State::OscEsc, 0x1b) => State::OscEsc,
                (State::OscEsc, b']') => {
                    self.buf.clear();
                    State::Osc
                }
                (State::OscEsc, _) => State::Ground,
                (State::Skip, 0x07) | (State::SkipEsc, b'\\') => State::Ground,
                (State::Skip, 0x1b) => State::SkipEsc,
                (State::SkipEsc, 0x1b) => State::SkipEsc,
                (State::SkipEsc, _) => State::Skip,
                (State::Skip, _) => State::Skip,
                (State::Ground, _) => State::Ground,
            };
        }
    }

    fn finish(&mut self, emit: &mut impl FnMut(TermEvent)) {
        let payload = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        let (cmd, rest) = payload.split_once(';').unwrap_or((payload.as_str(), ""));
        match cmd {
            "1" => emit(TermEvent::IconName(rest.to_owned())),
            "9" => {
                // `9;<digit>;…` is a ConEmu private command, not text.
                let conemu = {
                    let mut it = rest.chars();
                    matches!((it.next(), it.next()), (Some(d), Some(';')) if d.is_ascii_digit())
                        || (rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit())
                };
                if !conemu && !rest.is_empty() {
                    emit(TermEvent::Notification {
                        title: None,
                        body: rest.to_owned(),
                    });
                }
            }
            "777" => {
                if let Some(args) = rest.strip_prefix("notify;") {
                    let (title, body) = args.split_once(';').unwrap_or((args, ""));
                    emit(TermEvent::Notification {
                        title: Some(title.to_owned()),
                        body: body.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(chunks: &[&[u8]]) -> Vec<TermEvent> {
        let mut s = OscScanner::default();
        let mut out = Vec::new();
        for c in chunks {
            s.feed(c, |_, e| out.push(e));
        }
        out
    }

    #[test]
    fn recovers_icon_and_notifications_with_either_terminator() {
        assert_eq!(
            scan(&[b"x\x1b]1;term\x07y"]),
            vec![TermEvent::IconName("term".into())]
        );
        assert_eq!(
            scan(&[b"\x1b]9;build done\x1b\\"]),
            vec![TermEvent::Notification {
                title: None,
                body: "build done".into()
            }]
        );
        assert_eq!(
            scan(&[b"\x1b]777;notify;CI;all green; really\x07"]),
            vec![TermEvent::Notification {
                title: Some("CI".into()),
                body: "all green; really".into()
            }]
        );
    }

    #[test]
    fn sequences_split_across_chunks_still_parse() {
        let evs = scan(&[b"\x1b", b"]9;he", b"llo\x1b", b"\\"]);
        assert_eq!(
            evs,
            vec![TermEvent::Notification {
                title: None,
                body: "hello".into()
            }]
        );
    }

    #[test]
    fn conemu_private_commands_and_other_oscs_are_ignored() {
        assert!(scan(&[b"\x1b]9;4;1;50\x07"]).is_empty());
        assert!(scan(&[b"\x1b]9;4\x07"]).is_empty());
        assert!(scan(&[b"\x1b]0;title\x07\x1b]8;;http://x\x07"]).is_empty());
        assert!(scan(&[b"\x1b]9;\x07"]).is_empty());
    }

    #[test]
    fn aborted_and_oversized_sequences_do_not_leak_state() {
        // ESC + non-backslash inside an OSC aborts it; the next one is fine.
        let evs = scan(&[b"\x1b]9;lost\x1bX\x1b]9;kept\x07"]);
        assert_eq!(
            evs,
            vec![TermEvent::Notification {
                title: None,
                body: "kept".into()
            }]
        );
        let mut big = b"\x1b]9;".to_vec();
        big.extend(std::iter::repeat_n(b'a', OSC_MAX + 10));
        big.extend_from_slice(b"\x07\x1b]1;after\x07");
        assert_eq!(scan(&[&big]), vec![TermEvent::IconName("after".into())]);
        // CAN cancels.
        assert!(scan(&[b"\x1b]9;nope\x18tail\x07"]).is_empty());
    }

    #[test]
    fn the_queue_is_bounded_and_drains_oldest_first() {
        let mut q = EventQueue::default();
        for _ in 0..EVENT_QUEUE_CAP + 5 {
            q.push(TermEvent::Bell);
        }
        q.push(TermEvent::IconName("last".into()));
        let all = q.drain();
        assert_eq!(all.len(), EVENT_QUEUE_CAP);
        assert_eq!(all.last(), Some(&TermEvent::IconName("last".into())));
        assert!(q.drain().is_empty());
    }
}
