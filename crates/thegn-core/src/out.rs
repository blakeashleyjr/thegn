//! The stdout *data* seam.
//!
//! thegn keeps a hard split: machine-readable results (JSON, TSV, resolved
//! paths, the values plugins parse) go to **stdout** via `out!`/`outln!`;
//! diagnostics go to **stderr** via `tracing`/`msg`. Clippy bans bare
//! `println!`/`print!` (see clippy.toml) so the two never get crossed — a stray
//! diagnostic `println!` corrupting the plugins' stdout contract is a real bug
//! class this seam exists to prevent.
#![allow(clippy::disallowed_macros)] // this module IS the sanctioned stdout path

use std::io::Write;

/// Write data to stdout with a trailing newline (drop-in for `println!`).
#[macro_export]
macro_rules! outln {
    () => { $crate::out::_line(std::format_args!("")) };
    ($($arg:tt)*) => { $crate::out::_line(std::format_args!($($arg)*)) };
}

/// Write data to stdout with no trailing newline (drop-in for `print!`).
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => { $crate::out::_raw(std::format_args!($($arg)*)) };
}

#[doc(hidden)]
pub fn _line(args: std::fmt::Arguments) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_fmt(args); // best-effort: stdout write: EPIPE on a closed |head pipe is normal
    let _ = o.write_all(b"\n"); // best-effort: stdout write: EPIPE on a closed |head pipe is normal
}

#[doc(hidden)]
pub fn _raw(args: std::fmt::Arguments) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_fmt(args); // best-effort: stdout write: EPIPE on a closed |head pipe is normal
}

/// Write one record (a line without its newline) to stdout as a single write of
/// the line and its newline, then flush. A reader of a stream that is cut short
/// sees whole lines only: the write is retried until every byte is out, and a
/// caller that stops between records leaves nothing half written.
pub fn record(line: &str) {
    let mut o = std::io::stdout().lock();
    let _ = write_record(&mut o, line); // best-effort: stdout write: EPIPE on a closed |head pipe is normal
}

fn write_record(out: &mut impl Write, line: &str) -> std::io::Result<()> {
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::write_record;
    use std::io::{Error, ErrorKind, Write};

    /// A pipe that is slow to drain: it takes a few bytes per call and is
    /// interrupted by a signal between calls.
    struct Trickle {
        written: Vec<u8>,
        calls: usize,
    }

    impl Write for Trickle {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self.calls.is_multiple_of(2) {
                return Err(Error::from(ErrorKind::Interrupted));
            }
            let taken = buf.len().min(3);
            self.written.extend_from_slice(&buf[..taken]);
            Ok(taken)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_record_is_written_whole_through_partial_and_interrupted_writes() {
        let line = "x".repeat(10_000);
        let mut out = Trickle {
            written: Vec::new(),
            calls: 0,
        };
        write_record(&mut out, &line).unwrap();
        assert_eq!(out.written, format!("{line}\n").into_bytes());
    }
}
