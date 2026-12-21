//! Bounded OSC 52 scanner. Pane output is denied unless a caller has explicit
//! clipboard-write consent; see docs/help/daemon-and-sessions.md.

pub(crate) const MAX_DECODED: usize = 64 * 1024;
pub(crate) const MAX_WIRE: usize = MAX_DECODED.div_ceil(3) * 4 + 9;

#[derive(Debug, Default)]
enum State {
    #[default]
    Text,
    Escape,
    Osc {
        escape: bool,
    },
    Discard {
        escape: bool,
    },
    SkipString {
        escape: bool,
    },
}

#[derive(Debug, Default)]
// Reset this parser only through `pty_drain::reset_terminal_streams`, which
// also resets the query parser; register any third streaming parser there.
pub(crate) struct Clipboard {
    state: State,
    partial: Vec<u8>,
    pending: Option<Vec<u8>>,
    refusal_reported: bool,
    #[cfg(test)]
    scanned: usize,
}

impl Clipboard {
    /// Reset the stream and report whether a complete pending set was discarded.
    /// An unfinished partial sequence is not a set and does not count.
    pub fn reset(&mut self) -> bool {
        let discarded = self.pending.take().is_some();
        self.refusal_reported = false;
        self.state = State::Text;
        self.partial = Vec::new();
        discarded
    }

    /// Scan pane output, retaining a validated write only when the caller has
    /// explicit consent to let that pane change the outer clipboard.
    pub fn feed(&mut self, input: &[u8], allow_write: bool) {
        if !allow_write {
            self.reset();
            return;
        }
        for &byte in input {
            #[cfg(test)]
            {
                self.scanned += 1;
            }
            match self.state {
                State::Text => {
                    if byte == 0x1b {
                        self.state = State::Escape;
                    }
                }
                State::Escape => {
                    self.state = match byte {
                        b']' => {
                            self.partial.extend_from_slice(b"\x1b]");
                            State::Osc { escape: false }
                        }
                        b'P' | b'_' | b'^' | b'X' => State::SkipString { escape: false },
                        0x1b => State::Escape,
                        _ => State::Text,
                    };
                }
                State::Osc { escape } => {
                    let ended = byte == 7 || escape && byte == b'\\';
                    // CAN/SUB and ESC-not-ST abort the OSC, exactly as they
                    // abort a control string below; staying in Discard would
                    // hide the next sequence until its terminator.
                    if !ended && (byte == 0x18 || byte == 0x1a || escape) {
                        self.partial = Vec::new();
                        self.state = self.after_abort(byte, escape);
                        continue;
                    }
                    if self.partial.len() == MAX_WIRE {
                        self.partial = Vec::new();
                        self.state = if ended {
                            State::Text
                        } else {
                            State::Discard {
                                escape: byte == 0x1b,
                            }
                        };
                        continue;
                    }
                    // Vec's geometric capacity must obey the wire allocation
                    // cap as well as its length (MAX_WIRE is not a power of 2).
                    if self.partial.len() == self.partial.capacity() {
                        let capacity = (self.partial.capacity() * 2).clamp(8, MAX_WIRE);
                        self.partial.reserve_exact(capacity - self.partial.len());
                    }
                    self.partial.push(byte);
                    if ended {
                        let end = self.partial.len() - if byte == 7 { 1 } else { 2 };
                        if valid_set(&self.partial[2..end]) {
                            self.pending = Some(std::mem::take(&mut self.partial));
                            self.refusal_reported = false;
                        } else {
                            self.partial.clear();
                        }
                        self.state = State::Text;
                    } else if byte.is_ascii_control() && byte != 0x1b {
                        self.partial = Vec::new();
                        self.state = State::Discard {
                            escape: byte == 0x1b,
                        };
                    } else {
                        self.state = State::Osc {
                            escape: byte == 0x1b,
                        };
                    }
                }
                State::SkipString { escape } => {
                    // CAN/SUB abort control strings. ESC followed by anything
                    // except ST aborts the string and starts a fresh escape
                    // sequence with the byte that followed ESC.
                    if byte == 0x18 || byte == 0x1a || escape && byte == b'\\' {
                        self.state = State::Text;
                    } else if escape {
                        self.state = self.after_abort(byte, true);
                    } else {
                        self.state = State::SkipString {
                            escape: byte == 0x1b,
                        };
                    }
                }
                State::Discard { escape } => {
                    self.state = if byte == 7 || escape && byte == b'\\' {
                        State::Text
                    } else if byte == 0x18 || byte == 0x1a || escape {
                        self.after_abort(byte, escape)
                    } else {
                        State::Discard {
                            escape: byte == 0x1b,
                        }
                    };
                }
            }
        }
    }

    /// State after a string sequence is aborted by `byte`: CAN/SUB return to
    /// text; the byte after an aborting ESC starts a fresh escape sequence
    /// through the same transitions as a top-level one. A bare ESC defers.
    fn after_abort(&mut self, byte: u8, escape: bool) -> State {
        if !escape {
            return if byte == 0x1b {
                State::Escape
            } else {
                State::Text
            };
        }
        match byte {
            b']' => {
                self.partial.extend_from_slice(b"\x1b]");
                State::Osc { escape: false }
            }
            b'P' | b'_' | b'^' | b'X' => State::SkipString { escape: false },
            0x1b => State::Escape,
            _ => State::Text,
        }
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn refusal_was_reported(&self) -> bool {
        self.refusal_reported
    }

    /// A refused write stays owned by this pane. Rejected input cannot replace
    /// it; a later validated set can. Successful admission transfers ownership.
    pub fn submit(&mut self, admit: impl FnOnce(Vec<u8>) -> Result<(), Vec<u8>>) -> bool {
        if let Some(bytes) = self.pending.take() {
            match admit(bytes) {
                Ok(()) => {
                    self.refusal_reported = false;
                    false
                }
                Err(bytes) => {
                    let report = !self.refusal_reported;
                    self.refusal_reported = true;
                    self.pending = Some(bytes);
                    report
                }
            }
        } else {
            false
        }
    }
}

fn sextet(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Exact two-field set grammar; padding and unused low bits must be canonical.
fn valid_set(body: &[u8]) -> bool {
    let Some(rest) = body.strip_prefix(b"52;") else {
        return false;
    };
    if rest.len() < 3
        || !matches!(rest[0], b'c' | b'p' | b'q' | b's' | b'0'..=b'7')
        || rest[1] != b';'
    {
        return false;
    }
    let data = &rest[2..];
    if data.is_empty() || data.len() % 4 != 0 {
        return false;
    }
    let padding = data.iter().rev().take_while(|&&b| b == b'=').count();
    if padding > 2 {
        return false;
    }
    let decoded = data.len() / 4 * 3 - padding;
    if decoded == 0 || decoded > MAX_DECODED {
        return false;
    }
    let payload = &data[..data.len() - padding];
    if !payload.iter().all(|&b| sextet(b).is_some()) {
        return false;
    }
    let Some(last) = payload.last().and_then(|&b| sextet(b)) else {
        return false;
    };
    match padding {
        2 => last & 15 == 0,
        1 => last & 3 == 0,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pending(c: &mut Clipboard) -> Option<Vec<u8>> {
        let mut result = None;
        c.submit(|bytes| {
            result = Some(bytes);
            Ok(())
        });
        result
    }
    #[test]
    fn all_selectors_and_terminators_survive_every_split() {
        for selector in b"cpqs01234567" {
            for terminator in [b"\x07".as_slice(), b"\x1b\\".as_slice()] {
                let mut wire = b"\x1b]52;".to_vec();
                wire.push(*selector);
                wire.extend_from_slice(b";eA==");
                wire.extend_from_slice(terminator);
                for split in 0..=wire.len() {
                    let mut c = Clipboard::default();
                    c.feed(&wire[..split], true);
                    c.feed(&wire[split..], true);
                    assert_eq!(pending(&mut c), Some(wire.clone()));
                    assert_eq!(c.scanned, wire.len());
                }
            }
        }
    }

    #[test]
    fn pane_clipboard_writes_require_explicit_consent() {
        for wire in [
            b"\x1b]52;c;U0VDUkVU\x07".as_slice(),
            b"\x1b]52;p;U0VDUkVU\x1b\\".as_slice(),
            b"\x1b]52;c;?\x07".as_slice(),
        ] {
            let mut clipboard = Clipboard::default();
            clipboard.feed(wire, false);
            assert!(!clipboard.has_pending());
            let mut emitted = Vec::new();
            assert!(!clipboard.submit(|bytes| {
                emitted = bytes;
                Ok(())
            }));
            assert!(emitted.is_empty());
        }
    }
    #[test]
    fn reads_clears_ambiguous_fields_and_noncanonical_data_never_replace_a_set() {
        for body in [
            "52;c;?",
            "52;;eA==",
            "52;c;",
            "52;cp;eA==",
            "52;x;eA==",
            "52;c;eA==;x",
            "52;c;eB==",
            "52;c;eA=",
            "52;c;====",
            "52;c;YQ==\n",
            "52;c;YQ==?",
            "52;c;YQ\x1bZ==",
        ] {
            let mut c = Clipboard::default();
            c.feed(b"\x1b]52;c;eA==\x07", true);
            c.submit(Err);
            c.feed(format!("\x1b]{body}\x07").as_bytes(), true);
            assert_eq!(
                pending(&mut c).as_deref(),
                Some(b"\x1b]52;c;eA==\x07".as_slice()),
                "{body:?}"
            );
        }
    }

    #[test]
    fn refused_clipboard_set_reports_once_until_replaced_or_admitted() {
        let mut clipboard = Clipboard::default();
        clipboard.feed(b"\x1b]52;c;eA==\x07", true);
        assert!(clipboard.submit(Err));
        assert!(!clipboard.submit(Err));
        assert!(!clipboard.submit(|_| Ok(())));

        clipboard.feed(b"\x1b]52;c;eQ==\x07", true);
        assert!(clipboard.submit(Err));
    }
    #[test]
    fn valid_replacement_is_latest_and_panes_are_isolated() {
        let mut a = Clipboard::default();
        let mut b = Clipboard::default();
        a.feed(b"\x1b]52;c;eA==\x07", true);
        a.submit(Err);
        a.feed(b"\x1b]52;c;eQ==\x07", true);
        b.feed(b"\x1b]52;c;eg==\x07", true);
        assert_eq!(
            pending(&mut a).as_deref(),
            Some(b"\x1b]52;c;eQ==\x07".as_slice())
        );
        assert_eq!(
            pending(&mut b).as_deref(),
            Some(b"\x1b]52;c;eg==\x07".as_slice())
        );
    }
    #[test]
    fn maximum_decoded_size_and_oversize_discard_are_bounded_linear() {
        let mut wire = b"\x1b]52;c;".to_vec();
        wire.extend(vec![b'A'; MAX_DECODED / 3 * 4]);
        wire.extend_from_slice(b"AA==\x1b\\");
        let mut c = Clipboard::default();
        for byte in &wire {
            c.feed(&[*byte], true);
            assert!(c.partial.capacity() <= MAX_WIRE);
        }
        assert_eq!(pending(&mut c), Some(wire.clone()));
        assert_eq!(c.scanned, wire.len());
        c.feed(b"\x1b]52;c;", true);
        c.feed(&vec![b'A'; MAX_WIRE * 2], true);
        c.feed(b"\x1b", true);
        c.feed(b"\\", true);
        assert!(!c.has_pending());
        assert!(c.partial.is_empty());
        c.feed(b"\x1b]52;c;eA==\x07", true);
        assert!(c.has_pending());
    }
    #[test]
    fn control_string_bodies_without_esc_are_inert_and_esc_aborts_them() {
        for kind in b"P_^X" {
            let mut c = Clipboard::default();
            c.feed(&[0x1b, *kind], true);
            // OSC-looking text and BEL remain inert until ST; an ESC would
            // abort the control string and begin a new sequence.
            c.feed(b"payload]52;c;eA==\x07more]52;c;eQ==\x07\x1b", true);
            assert!(!c.has_pending());
            c.feed(b"\\\x1b]52;c;eg==\x07", true);
            assert_eq!(
                pending(&mut c).as_deref(),
                Some(b"\x1b]52;c;eg==\x07".as_slice())
            );
        }

        let mut c = Clipboard::default();
        c.feed(b"\x1bPpayload\x1b]52;c;eA==\x07", true);
        assert_eq!(
            pending(&mut c).as_deref(),
            Some(b"\x1b]52;c;eA==\x07".as_slice())
        );
    }

    #[test]
    fn aborted_apc_does_not_hide_following_osc52() {
        for abort in [b"\x18".as_slice(), b"\x1b]".as_slice()] {
            let mut c = Clipboard::default();
            c.feed(b"\x1b_payload", true);
            c.feed(abort, true);
            if abort == b"\x1b]" {
                c.feed(b"52;c;eA==\x07", true);
            } else {
                c.feed(b"\x1b]52;c;eA==\x07", true);
            }
            assert_eq!(
                pending(&mut c).as_deref(),
                Some(b"\x1b]52;c;eA==\x07".as_slice())
            );
        }
    }

    #[test]
    fn aborted_osc_does_not_hide_following_osc52() {
        // Each prefix aborts an OSC (CAN, SUB, or ESC that is not ST), in a
        // retained OSC and in an oversized one being discarded.
        let oversized = {
            let mut v = b"\x1b]52;c;".to_vec();
            v.extend(vec![b'A'; MAX_WIRE + 1]);
            v
        };
        for prefix in [b"\x1b]52;c;eA".to_vec(), oversized] {
            for abort in [b"\x18".as_slice(), b"\x1a", b"\x1bZ", b"\x1b"] {
                let mut c = Clipboard::default();
                c.feed(&prefix, true);
                c.feed(abort, true);
                if abort == b"\x1b" {
                    // ESC itself begins the following OSC.
                    c.feed(b"]52;c;eQ==\x07", true);
                } else {
                    c.feed(b"\x1b]52;c;eQ==\x07", true);
                }
                assert_eq!(
                    pending(&mut c).as_deref(),
                    Some(b"\x1b]52;c;eQ==\x07".as_slice()),
                    "abort {abort:?} after {} prefix bytes",
                    prefix.len()
                );
            }
        }
    }

    #[test]
    fn barrier_discards_both_partial_and_refused_pending() {
        let mut c = Clipboard::default();
        c.feed(b"\x1b]52;c;eA==\x07\x1b]52;c;", true);
        c.submit(Err);
        c.reset();
        c.feed(b"eQ==\x07", true);
        assert!(!c.has_pending());
        c.feed(b"\x1b]52;c;eg==\x07", true);
        assert!(c.has_pending());
    }

    #[test]
    fn reset_reports_only_a_discarded_complete_set() {
        let mut c = Clipboard::default();
        assert!(!c.reset());

        c.feed(b"\x1b]52;c;eA==\x07", true);
        c.submit(Err);
        assert!(c.reset());

        c.feed(b"\x1b]52;c;eA==\x07", true);
        assert_eq!(pending(&mut c), Some(b"\x1b]52;c;eA==\x07".to_vec()));
        assert!(!c.reset());

        c.feed(b"\x1b]52;c;", true);
        assert!(!c.reset());
    }
}
