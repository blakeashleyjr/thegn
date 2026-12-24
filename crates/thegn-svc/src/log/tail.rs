//! Bounded, pollable log following. File identity survives rename, unlike a
//! pathname. Initial history is skipped; replacement generations start at zero.
//! Copytruncate followed by regrowth past our cursor between polls is inherently
//! indistinguishable from append and is not promised lossless delivery here.

use same_file::Handle;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const READ_BUDGET: usize = 64 * 1024;
const LINE_LIMIT: usize = 1024 * 1024;

/// Open `path` for following only when it names a regular file. The log path
/// comes from configuration and its directory may be writable by others, so a
/// leaf symlink, FIFO, device or directory planted there must not reach the
/// reader: a device such as `/dev/zero` never runs dry and would pin the
/// tailer in its drain loop, and a FIFO would park it in `open` until a writer
/// appeared. The shared opener refuses leaf symlinks and judges the opened
/// descriptor, not the pathname.
fn open_regular(path: &Path) -> std::io::Result<Handle> {
    let file = thegn_core::fsperm::open_regular_file_nofollow(path)?;
    Handle::from_file(file)
}

struct Active {
    handle: Handle,
    offset: u64,
    partial: Vec<u8>,
    scratch: Vec<u8>,
    truncated: bool,
    discard_prefix: bool,
}

impl Active {
    fn open(mut handle: Handle, skip_history: bool) -> std::io::Result<Self> {
        let offset = if skip_history {
            handle.as_file_mut().seek(SeekFrom::End(0))?
        } else {
            0
        };
        let discard_prefix = if skip_history && offset > 0 {
            handle.as_file_mut().seek(SeekFrom::Start(offset - 1))?;
            let mut last = [0];
            handle.as_file_mut().read_exact(&mut last)?;
            last[0] != b'\n'
        } else {
            false
        };
        Ok(Self {
            handle,
            offset,
            partial: Vec::new(),
            scratch: Vec::new(),
            truncated: false,
            discard_prefix,
        })
    }

    fn read(&mut self, budget: usize, lines: &mut Vec<String>) -> std::io::Result<usize> {
        if self.handle.as_file().metadata()?.len() < self.offset {
            self.handle.as_file_mut().seek(SeekFrom::Start(0))?;
            self.offset = 0;
            self.partial.clear();
            self.truncated = false;
            self.discard_prefix = false;
        }
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        if scratch.capacity() < budget {
            scratch.reserve_exact(budget);
        }
        let read = self
            .handle
            .as_file_mut()
            .take(budget as u64)
            .read_to_end(&mut scratch);
        let n = match read {
            Ok(n) => n,
            Err(error) => {
                self.scratch = scratch;
                return Err(error);
            }
        };
        self.offset += n as u64;
        for &byte in &scratch {
            if self.discard_prefix {
                if byte == b'\n' {
                    self.discard_prefix = false;
                }
                continue;
            }
            if byte == b'\n' {
                if self.partial.last() == Some(&b'\r') {
                    self.partial.pop();
                }
                let mut line = String::from_utf8_lossy(&self.partial).into_owned();
                if self.truncated {
                    line.push_str(" [log record truncated at 1 MiB]");
                }
                lines.push(line);
                self.partial.clear();
                self.truncated = false;
            } else if self.partial.len() < LINE_LIMIT {
                self.partial.push(byte);
            } else {
                self.truncated = true;
            }
        }
        scratch.clear();
        self.scratch = scratch;
        Ok(n)
    }
}

pub(super) struct FileFollower {
    path: PathBuf,
    active: Option<Active>,
    first_poll: bool,
    more: bool,
}

impl FileFollower {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            active: None,
            first_poll: true,
            more: false,
        }
    }

    /// Read at most READ_BUDGET bytes, including any retired generation. On
    /// replacement, retire the old descriptor after this one bounded drain even
    /// if its writer is still appending; otherwise the new file could starve.
    /// A partial retired record is dropped, never joined to replacement bytes.
    pub(super) fn poll(&mut self) -> Vec<String> {
        self.poll_with_open(Active::open)
    }

    fn poll_with_open(
        &mut self,
        mut open: impl FnMut(Handle, bool) -> std::io::Result<Active>,
    ) -> Vec<String> {
        let skip_history = std::mem::take(&mut self.first_poll);
        let mut lines = Vec::new();
        let mut remaining = READ_BUDGET;
        self.more = false;
        // best-effort: a temporarily missing/unreadable path is retried next poll
        // (a non-regular file is refused the same way)
        if let Ok(handle) = open_regular(&self.path) {
            let replaced = self
                .active
                .as_ref()
                .is_some_and(|active| active.handle != handle);
            if replaced {
                if let Some(active) = &mut self.active {
                    // best-effort: a retired descriptor error must not strand its replacement
                    remaining -= active.read(remaining, &mut lines).unwrap_or(0);
                }
                self.active = None;
            }
            if self.active.is_none() {
                // best-effort: failed attach is retried; replacement history starts at zero
                match open(handle, skip_history) {
                    Ok(active) => self.active = Some(active),
                    Err(_) => {
                        self.first_poll = skip_history;
                        return lines;
                    }
                }
            }
        }
        if let Some(active) = &mut self.active {
            // best-effort: transient reads are retried without terminating the follower
            self.more = active
                .read(remaining, &mut lines)
                .is_ok_and(|n| n == remaining);
        }
        lines
    }

    pub(super) fn has_more(&self) -> bool {
        self.more
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    fn append(path: &std::path::Path, bytes: &[u8]) {
        OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, FileFollower) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.log");
        fs::write(&path, b"historical\n").unwrap();
        let mut reader = FileFollower::new(path.clone());
        assert!(reader.poll().is_empty());
        (dir, path, reader)
    }

    #[test]
    fn skips_history_and_waits_for_a_complete_record() {
        let (_dir, path, mut reader) = fixture();
        append(&path, b"hel");
        assert!(reader.poll().is_empty());
        append(&path, b"lo\r\nnext\n");
        assert_eq!(reader.poll(), ["hello", "next"]);
        assert!(reader.poll().is_empty());
    }

    #[test]
    fn rotation_drains_old_complete_lines_then_reads_new_from_zero() {
        let (dir, path, mut reader) = fixture();
        append(&path, b"old complete\nold partial");
        fs::rename(&path, dir.path().join("retired.log")).unwrap();
        fs::write(&path, b"replacement\n").unwrap();
        assert_eq!(reader.poll(), ["old complete", "replacement"]);
        assert!(reader.poll().is_empty());
    }

    #[test]
    fn missing_path_and_recreation_keep_the_follower_alive() {
        let (dir, path, mut reader) = fixture();
        let retired = dir.path().join("retired.log");
        fs::rename(&path, &retired).unwrap();
        append(&retired, b"old tail\n");
        assert_eq!(reader.poll(), ["old tail"]);
        assert!(reader.poll().is_empty());
        fs::write(&path, b"new head\n").unwrap();
        assert_eq!(reader.poll(), ["new head"]);
    }

    #[test]
    fn initially_absent_file_is_read_when_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("later.log");
        let mut reader = FileFollower::new(path.clone());
        assert!(reader.poll().is_empty());
        fs::write(&path, b"first\n").unwrap();
        assert_eq!(reader.poll(), ["first"]);
    }

    #[test]
    fn failed_initial_attach_keeps_skipping_history_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.log");
        fs::write(&path, b"historical\n").unwrap();
        let mut reader = FileFollower::new(path.clone());
        let mut fail_once = true;
        let first = reader.poll_with_open(|handle, skip_history| {
            assert!(skip_history);
            if fail_once {
                fail_once = false;
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "injected initial attach failure",
                ))
            } else {
                Active::open(handle, skip_history)
            }
        });
        assert!(first.is_empty());
        assert!(!fail_once);

        let retry = reader.poll();
        assert!(retry.is_empty());
        append(&path, b"later\n");
        assert_eq!(reader.poll(), ["later"]);
        assert!(reader.poll().is_empty());
    }

    #[test]
    fn initial_attachment_does_not_emit_the_suffix_of_historical_partial_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.log");
        fs::write(&path, b"old incomplete").unwrap();
        let mut reader = FileFollower::new(path.clone());
        assert!(reader.poll().is_empty());
        append(&path, b" suffix\nnew line\n");
        assert_eq!(reader.poll(), ["new line"]);
    }

    #[test]
    fn observed_truncation_resets_cursor_and_partial_record() {
        let (_dir, path, mut reader) = fixture();
        append(&path, b"unfinished previous generation");
        assert!(reader.poll().is_empty());
        fs::write(&path, b"new\n").unwrap();
        assert_eq!(reader.poll(), ["new"]);
    }

    #[test]
    fn retired_writer_cannot_starve_replacement() {
        let (dir, path, mut reader) = fixture();
        let retired = dir.path().join("retired.log");
        fs::rename(&path, &retired).unwrap();
        append(&retired, &vec![b'x'; READ_BUDGET * 2]);
        fs::write(&path, b"replacement\n").unwrap();
        assert!(reader.poll().is_empty()); // at most one budget spent on retired
        append(&retired, &vec![b'y'; READ_BUDGET]);
        assert_eq!(reader.poll(), ["replacement"]);
    }

    #[cfg(unix)]
    #[test]
    fn device_at_the_log_path_is_never_followed() {
        let mut reader = FileFollower::new(PathBuf::from("/dev/zero"));
        for _ in 0..3 {
            assert!(reader.poll().is_empty());
            // An endless device reports a full budget on every poll, which
            // would keep the tailer draining without ever waiting.
            assert!(!reader.has_more());
            assert!(reader.active.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_device_at_the_log_path_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.log");
        std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
        let mut reader = FileFollower::new(path.clone());
        for _ in 0..3 {
            assert!(reader.poll().is_empty());
            assert!(!reader.has_more());
            assert!(reader.active.is_none());
        }
        // A regular file that later appears at the path is still followed.
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"first\n").unwrap();
        assert_eq!(reader.poll(), ["first"]);
    }

    #[cfg(unix)]
    #[test]
    fn leaf_symlink_to_private_file_is_never_followed_across_rotation() {
        let (dir, path, mut reader) = fixture();
        let private = dir.path().join("private.txt");
        fs::write(&private, b"private canary\n").unwrap();
        fs::rename(&path, dir.path().join("retired.log")).unwrap();
        std::os::unix::fs::symlink(&private, &path).unwrap();
        append(&private, b"later private canary\n");
        for _ in 0..3 {
            let leaked = reader.poll();
            assert!(
                leaked.is_empty(),
                "leaf symlink leaked its target: {leaked:?}"
            );
        }
        // A regular file that later appears at the path is still followed.
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"recovered\n").unwrap();
        assert_eq!(reader.poll(), ["recovered"]);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_at_the_log_path_does_not_block_or_attach() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.log");
        let raw_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `raw_path` is a NUL-terminated string that outlives the call.
        let created = unsafe { libc::mkfifo(raw_path.as_ptr(), 0o600) };
        assert_eq!(
            created,
            0,
            "creating the FIFO fixture failed: {}",
            std::io::Error::last_os_error()
        );
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = FileFollower::new(path);
            let lines = reader.poll();
            // best-effort: the receiver is gone only after the test already failed
            drop(done.send((lines, reader.active.is_none())));
        });
        // No writer ever opens the FIFO, so a blocking open would never return.
        let (lines, detached) = finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("opening a writerless FIFO must not block the follower");
        assert!(lines.is_empty());
        assert!(detached);
    }

    #[test]
    fn repeated_poll_reuses_its_read_buffer() {
        let (_dir, path, mut reader) = fixture();
        let line = vec![b'x'; 50 * 1024];
        append(&path, &line);
        append(&path, b"\n");
        assert_eq!(reader.poll().len(), 1);

        append(&path, &line);
        append(&path, b"\n");
        let (lines, counts) = crate::bridge::test_alloc::measure(|| reader.poll());
        assert_eq!(lines.len(), 1);
        assert!(
            counts.requested_bytes < 80 * 1024,
            "a steady poll allocated {} bytes for a {} byte line",
            counts.requested_bytes,
            line.len()
        );
    }

    #[test]
    fn oversized_partial_records_have_bounded_memory() {
        let (_dir, path, mut reader) = fixture();
        append(&path, &vec![b'x'; LINE_LIMIT + READ_BUDGET]);
        for _ in 0..(LINE_LIMIT / READ_BUDGET + 1) {
            assert!(reader.poll().is_empty());
            assert!(reader.active.as_ref().unwrap().partial.len() <= LINE_LIMIT);
        }
        append(&path, b"\nnext\n");
        let lines = reader.poll();
        assert!(lines[0].ends_with(" [log record truncated at 1 MiB]"));
        assert_eq!(lines[1], "next");
    }
}
