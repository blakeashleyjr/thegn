//! Outer-terminal capability probe (the impure I/O seam).
//!
//! Env detection ([`thegn_core::termcaps::detect`]) is authoritative, but a
//! terminal reached over `ssh`/`tmux` can carry a generic `TERM` / no
//! `COLORTERM` while actually being a modern truecolor emulator. This probe
//! writes four queries — the kitty keyboard flags (`CSI ? u`) and XTQMODKEYS
//! (`CSI ? 4 m`) from [`thegn_core::termcaps::KEYBOARD_QUERIES`], then an
//! XTVERSION query (`CSI > q`) and Primary Device Attributes (`CSI c`) — and
//! reads the raw reply, so [`thegn_core::termcaps::apply_probe`] can upgrade
//! the env baseline and [`thegn_core::termcaps::ProbeResult::ctrl_digit_reportable`]
//! can say whether `Ctrl+<digit>` chords can reach thegn at all (THE-70).
//!
//! **It runs once at startup, after `set_raw_mode()` but BEFORE termwiz's
//! `BufferedTerminal` (and its input reader thread) takes the tty** — so we own
//! the fd, read the response cleanly, and the very first frame already reflects
//! the probe (no re-render flash). termwiz 0.23 can't surface DA/XTVERSION
//! replies through its input layer (they spill as key events — the same limit
//! that disables the kitty keyboard protocol), which is exactly why the read is
//! done here instead.
//!
//! Cost & safety: gated to a real tty on both stdin and stdout (skipped in
//! pipes / CI / tests), and bounded by a short deadline so a terminal that
//! never answers can't stall launch beyond `PROBE_BUDGET`. Interactive
//! terminals answer in a few ms; the read returns as soon as the DA terminator
//! arrives.

/// Query the outer terminal and interpret its reply. Returns `None` when the
/// probe is skipped (not a tty, disabled, or non-Unix) so the caller keeps env
/// detection. Never blocks longer than the probe budget.
///
/// Non-Unix targets have no `poll`/`isatty` raw-fd read path here, so the probe
/// is a no-op and env detection stands (which already covers Windows Terminal
/// via `WT_SESSION`).
#[cfg(not(unix))]
pub fn probe_outer_terminal() -> Option<thegn_core::termcaps::ProbeResult> {
    None
}

#[cfg(unix)]
pub use unix::probe_outer_terminal;

/// Probe the outer terminal from a **plain CLI subcommand**, entering and
/// leaving raw mode around it.
///
/// [`probe_outer_terminal`] assumes the caller already owns a raw tty — true in
/// the compositor, which probes between `set_raw_mode()` and termwiz's
/// `BufferedTerminal`. A subcommand like `thegn doctor` owns nothing, and in
/// cooked mode the terminal's reply is line-buffered and echoed instead of read.
///
/// Without this, `doctor` reported env-only capabilities while the compositor
/// rendered probe-upgraded ones — the two disagreeing about the same terminal,
/// in exactly the ssh/tmux case the probe exists to rescue, from the tool people
/// run to explain the compositor's behaviour.
///
/// `None` whenever the probe would be skipped anyway (not a tty — so piping
/// `doctor --json` is untouched — or `THEGN_PROBE_MS=0`), and bounded by the
/// same budget. The terminal is restored on every path, including a panic,
/// because termwiz's `Terminal` restores the original termios on drop.
pub fn probe_outer_terminal_cli() -> Option<thegn_core::termcaps::ProbeResult> {
    use std::io::IsTerminal as _;
    use termwiz::caps::Capabilities;
    use termwiz::terminal::{Terminal as _, new_terminal};

    // Cheap pre-checks first: never construct a terminal we won't use.
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return None;
    }
    // Same construction as `cmd/attach.rs` — the other CLI subcommand that takes
    // the tty. `term` drops at the end of this function and restores cooked mode.
    let caps = Capabilities::new_from_env().ok()?;
    let mut term = new_terminal(caps).ok()?;
    term.set_raw_mode().ok()?;
    let out = {
        #[cfg(unix)]
        {
            unix::probe_outer_terminal_to(&mut std::io::stderr().lock())
        }
        #[cfg(not(unix))]
        {
            probe_outer_terminal()
        }
    };
    // best-effort: dropping `term` restores termios regardless, but ask first so
    // the restore is ordered rather than implicit.
    let _ = term.set_cooked_mode(); // best-effort: probe teardown: the terminal restores itself at exit
    out
}

#[cfg(unix)]
mod unix {
    use std::io::IsTerminal as _;
    use std::os::fd::AsRawFd as _;
    use std::time::{Duration, Instant};

    use thegn_core::termcaps::{ProbeResult, interpret_probe};

    /// Upper bound on how long the probe may wait for a reply before giving up
    /// and falling back to env detection. Kept well under the launch budget;
    /// overridable via `THEGN_PROBE_MS` (0 disables the probe entirely).
    const PROBE_BUDGET: Duration = Duration::from_millis(80);

    /// Ceiling on a `THEGN_PROBE_MS` override: a terminal that never answers
    /// must not stall startup for longer than this, however large the value.
    const PROBE_BUDGET_MAX: Duration = Duration::from_secs(2);

    fn budget() -> Option<Duration> {
        budget_from(std::env::var("THEGN_PROBE_MS").ok().as_deref())
    }

    /// Parse a `THEGN_PROBE_MS` value: `0` disables the probe, a number is
    /// clamped to [`PROBE_BUDGET_MAX`], and anything else falls back to the
    /// default budget.
    fn budget_from(value: Option<&str>) -> Option<Duration> {
        match value.map(|v| v.trim().parse::<u64>()) {
            Some(Ok(0)) => None, // explicitly disabled
            Some(Ok(ms)) => Some(Duration::from_millis(ms).min(PROBE_BUDGET_MAX)),
            Some(Err(_)) | None => Some(PROBE_BUDGET),
        }
    }

    /// Deadline `budget` after `now`, falling back to the default budget when
    /// the sum would overflow the platform's `Instant`.
    fn deadline_after(now: Instant, budget: Duration) -> Instant {
        now.checked_add(budget)
            .or_else(|| now.checked_add(PROBE_BUDGET))
            .unwrap_or(now)
    }

    /// Query the outer terminal and interpret its reply. Returns `None` when the
    /// probe is skipped (not a tty, or disabled) so the caller keeps env detection.
    /// Never blocks longer than the probe budget.
    pub fn probe_outer_terminal() -> Option<ProbeResult> {
        probe_outer_terminal_to(&mut std::io::stdout().lock())
    }

    /// CLI probes write terminal queries to stderr so machine-readable stdout
    /// stays parseable when both streams are attached to a terminal.
    pub fn probe_outer_terminal_to<W: std::io::Write>(out: &mut W) -> Option<ProbeResult> {
        let stdin = std::io::stdin();
        let in_fd = stdin.as_raw_fd();
        if !stdin.is_terminal() || !std::io::stdout().is_terminal() {
            return None;
        }
        let deadline_budget = budget()?;

        // Keyboard questions first, then XTVERSION, then Primary DA LAST:
        // terminals answer in order, so seeing the DA terminator (`c`) means
        // every earlier reply already arrived → we can stop. Anything asked
        // *after* the DA would be cut off by that early break. The four
        // queries are one batch inside the one budget — no extra round trip.
        //
        // `KEYBOARD_QUERIES` = kitty keyboard flags (`CSI ? u`) + XTQMODKEYS
        // (`CSI ? 4 m`), and ends with a plain `CSI m`: the XTQMODKEYS query
        // carries a private-parameter marker, and a sloppy parser that ignores
        // the marker would read it as `SGR 4` (underline) — the reset undoes
        // that. Don't drop it.
        out.write_all(thegn_core::termcaps::KEYBOARD_QUERIES).ok()?;
        out.write_all(b"\x1b[>q\x1b[c").ok()?;
        out.flush().ok()?;

        let deadline = deadline_after(Instant::now(), deadline_budget);
        let buf = read_reply(&mut stdin.lock(), deadline, |remaining| {
            wait_readable(in_fd, remaining)
        });
        Some(interpret_probe(&buf))
    }

    /// Collect the terminal's reply until the Primary DA terminator, EOF, an
    /// error, or the deadline. `wait` polls the underlying fd.
    ///
    /// `reader` is std's buffered stdin: one `fill_buf` can pull a whole
    /// multi-reply burst into its internal buffer. Everything buffered is
    /// consumed at once, because the fd poll cannot see bytes that already left
    /// the kernel — reading a small fixed chunk would strand the rest (often
    /// the DA reply itself) behind a poll that never fires again.
    fn read_reply<R: std::io::BufRead>(
        reader: &mut R,
        deadline: Instant,
        mut wait: impl FnMut(Duration) -> bool,
    ) -> Vec<u8> {
        let mut buf = Vec::with_capacity(64);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if !wait(remaining) {
                break; // timeout or error → stop, interpret what we have
            }
            match reader.fill_buf() {
                Ok([]) => break,
                Ok(bytes) => {
                    let n = bytes.len();
                    buf.extend_from_slice(bytes);
                    reader.consume(n);
                    // The DA reply (`ESC [ ? … c`) is the last thing we asked
                    // for, and `has_primary_da` matches it strictly: the kitty
                    // reply shares its `ESC [ ?` prefix and an XTVERSION name is
                    // free text that often contains a `c` (`Alacritty`), so a
                    // looser rule would stop here and leave the DA bytes in the
                    // tty for termwiz's reader to decode as stray keystrokes.
                    if thegn_core::termcaps::has_primary_da(&buf) {
                        break;
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        buf
    }

    /// Block until `fd` is readable or `timeout` elapses. Returns true if readable.
    fn wait_readable(fd: i32, timeout: Duration) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: single valid pollfd, count 1.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        rc > 0 && (pfd.revents & libc::POLLIN) != 0
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn probe_budget_override_is_clamped() {
            assert_eq!(budget_from(None), Some(PROBE_BUDGET));
            assert_eq!(budget_from(Some("0")), None);
            assert_eq!(budget_from(Some("nope")), Some(PROBE_BUDGET));
            assert_eq!(budget_from(Some(" 150 ")), Some(Duration::from_millis(150)));
            assert_eq!(budget_from(Some("999999999")), Some(PROBE_BUDGET_MAX));
            assert_eq!(
                budget_from(Some(&u64::MAX.to_string())),
                Some(PROBE_BUDGET_MAX)
            );
        }

        #[test]
        fn probe_deadline_does_not_panic_on_overflow() {
            let now = Instant::now();
            assert_eq!(deadline_after(now, PROBE_BUDGET), now + PROBE_BUDGET);
            // `Instant + Duration::MAX` panics; the deadline must not.
            let deadline = deadline_after(now, Duration::MAX);
            assert_eq!(deadline, now + PROBE_BUDGET);
        }

        #[test]
        fn read_reply_takes_a_whole_buffered_burst_longer_than_one_chunk() {
            // A realistic WezTerm-style reply: kitty flags, XTQMODKEYS,
            // XTVERSION, then Primary DA — over 64 bytes in one burst.
            let reply: &[u8] = b"\x1b[?0u\x1b[>4;2m\x1bP>|WezTerm 20240203-110809-5046fc22\x1b\\\x1b[?65;4;6;18;22c";
            assert!(reply.len() > 64);
            let mut reader = std::io::BufReader::with_capacity(8192, reply);
            // The fd reports readable once: afterwards every byte already sits
            // in the std buffer, invisible to poll.
            let mut polls = 0;
            let got = read_reply(&mut reader, Instant::now() + Duration::from_secs(5), |_| {
                polls += 1;
                polls == 1
            });
            assert_eq!(got, reply);
            assert!(thegn_core::termcaps::has_primary_da(&got));
        }
    }
}
