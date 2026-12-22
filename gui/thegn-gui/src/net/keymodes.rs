//! The keyboard mode a program asked for with xterm's `modifyOtherKeys`.
//!
//! The emulator tracks the kitty keyboard flags itself, but `CSI > 4 ; N m`
//! (modifyOtherKeys) is invisible to it: the TUI host learns it from its own
//! per-pane query parser (`thegn-host/src/queries.rs`), and a client that only
//! parses output never would. thegn's own TUI turns level 2 on at startup, so
//! a client hosting it has to follow the stream the same way or Shift+Enter
//! and every Ctrl+Shift chord reach the TUI as their legacy bytes.
//!
//! [`KeyModeScan`] is a byte-at-a-time scanner (a sequence may be split across
//! reads anywhere) that mirrors the host parser's rules: `CSI > 4 m` and
//! `CSI > 4 ; m` reset to 0, `CSI > 4 ; N m` sets `N` (capped at 3), `ESC c`
//! (RIS) resets. It keeps no more than [`MAX_CSI`] bytes of one sequence, so
//! hostile output cannot make it grow.

/// Longest CSI body kept; a longer sequence is discarded through its final byte.
const MAX_CSI: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Text,
    Escape,
    Csi,
    /// Inside an over-long CSI: skip to its final byte.
    Discard,
}

/// Follows `modifyOtherKeys` through a program's output.
#[derive(Clone, Debug, Default)]
pub struct KeyModeScan {
    state: State,
    body: Vec<u8>,
    level: u8,
}

impl KeyModeScan {
    /// A scanner with the mode off.
    pub fn new() -> Self {
        Self::default()
    }

    /// The `modifyOtherKeys` level the program set (`0`: off).
    pub fn level(&self) -> u8 {
        self.level
    }

    /// Whether the program can tell Shift+Enter (and the other modified keys)
    /// from their legacy bytes: level 1 or above.
    pub fn extended_keys(&self) -> bool {
        self.level >= 1
    }

    /// Start from `level` instead of 0 (see `PaneTerm::assume_modify_other_keys`).
    pub fn assume(&mut self, level: u8) {
        self.level = level.min(3);
    }

    /// Forget everything: a new screen replay starts from the default mode.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Scan `bytes` of program output.
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.state = match self.state {
                State::Text => {
                    if b == 0x1b {
                        State::Escape
                    } else {
                        State::Text
                    }
                }
                State::Escape => match b {
                    b'[' => {
                        self.body.clear();
                        State::Csi
                    }
                    0x1b => State::Escape,
                    b'c' => {
                        self.level = 0;
                        State::Text
                    }
                    _ => State::Text,
                },
                State::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.body.push(b);
                        self.apply();
                        self.body.clear();
                        State::Text
                    } else if b == 0x1b {
                        self.body.clear();
                        State::Escape
                    } else if self.body.len() >= MAX_CSI {
                        self.body.clear();
                        State::Discard
                    } else {
                        self.body.push(b);
                        State::Csi
                    }
                }
                State::Discard => {
                    if (0x40..=0x7e).contains(&b) {
                        State::Text
                    } else {
                        State::Discard
                    }
                }
            };
        }
    }

    /// A complete CSI body (parameters and final byte) is in `self.body`.
    fn apply(&mut self) {
        let Some(params) = self.body.strip_suffix(b"m") else {
            return;
        };
        let Some(value) = params.strip_prefix(b">4") else {
            return;
        };
        let level = match value {
            b"" | b";" => Some(0),
            [b';', rest @ ..] => parse_decimal(rest).map(|n| n.min(3) as u8),
            _ => None,
        };
        if let Some(level) = level {
            self.level = level;
        }
    }
}

fn parse_decimal(digits: &[u8]) -> Option<u32> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0u32, |n, d| {
        d.is_ascii_digit().then_some(())?;
        n.checked_mul(10)?.checked_add(u32::from(*d - b'0'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level_after(chunks: &[&[u8]]) -> u8 {
        let mut s = KeyModeScan::new();
        for c in chunks {
            s.feed(c);
        }
        s.level()
    }

    #[test]
    fn set_and_reset_follow_the_host_parser() {
        assert_eq!(level_after(&[b"\x1b[>4;2m"]), 2);
        assert_eq!(level_after(&[b"\x1b[>4;1m"]), 1);
        assert_eq!(level_after(&[b"\x1b[>4;2m\x1b[>4m"]), 0, "CSI > 4 m resets");
        assert_eq!(
            level_after(&[b"\x1b[>4;2m\x1b[>4;m"]),
            0,
            "CSI > 4 ; m resets"
        );
        assert_eq!(level_after(&[b"\x1b[>4;2m\x1b[>4;0m"]), 0);
        assert_eq!(level_after(&[b"\x1b[>4;9m"]), 3, "capped at level 3");
        assert_eq!(level_after(&[b"\x1b[>4;2m\x1bc"]), 0, "RIS resets");
    }

    #[test]
    fn other_sequences_are_ignored() {
        // Underline (SGR 4), a private marker without the 4, other keys.
        for s in [
            &b"\x1b[4m"[..],
            b"\x1b[>1;2m",
            b"\x1b[?4m",
            b"\x1b[>4;2:3m",
            b"\x1b[>4;x2m",
            b"\x1b[>4;99999999999m",
        ] {
            assert_eq!(level_after(&[s]), 0, "{s:?}");
        }
        // An unrelated sequence does not disturb a mode already set.
        assert_eq!(level_after(&[b"\x1b[>4;2m\x1b[1;32mhello\x1b[0m"]), 2);
    }

    #[test]
    fn a_sequence_split_anywhere_is_still_seen() {
        let seq: &[u8] = b"\x1b[>4;2m";
        for cut in 1..seq.len() {
            assert_eq!(
                level_after(&[&seq[..cut], &seq[cut..]]),
                2,
                "split at {cut}"
            );
        }
        let one_byte: Vec<&[u8]> = seq.chunks(1).collect();
        assert_eq!(level_after(&one_byte), 2);
    }

    #[test]
    fn an_overlong_sequence_is_discarded_and_the_scanner_recovers() {
        let mut s = KeyModeScan::new();
        let mut long = b"\x1b[>4;".to_vec();
        long.extend(std::iter::repeat_n(b'1', 4096));
        long.push(b'm');
        s.feed(&long);
        assert_eq!(s.level(), 0, "no level from a discarded sequence");
        assert!(s.body.capacity() < 4096, "memory stays bounded");
        s.feed(b"\x1b[>4;2m");
        assert_eq!(s.level(), 2, "the next sequence is read normally");
    }

    #[test]
    fn extended_keys_means_level_one_or_more() {
        let mut s = KeyModeScan::new();
        assert!(!s.extended_keys());
        s.feed(b"\x1b[>4;1m");
        assert!(s.extended_keys());
        s.reset();
        assert!(!s.extended_keys());
    }
}
