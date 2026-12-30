//! Unix impls of the platform seam: real fds, signals, and process groups.

use std::io;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[cfg(target_os = "macos")]
pub(crate) fn seatbelt_available() -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata("/usr/bin/sandbox-exec")
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(all(test, feature = "iroh"))]
pub(crate) fn make_world_readable_for_test(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
}

/// Columns of the terminal attached to stdout, when stdout is a terminal.
#[cfg(feature = "iroh")]
pub(crate) fn stdout_columns() -> Option<usize> {
    // SAFETY: an all-zero `winsize` is a valid value of this plain C struct.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ only writes a `winsize` into the live struct we pass;
    // a non-terminal stdout makes it fail with ENOTTY and leaves `ws` untouched.
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    (rc == 0 && ws.ws_col > 0).then_some(usize::from(ws.ws_col))
}

impl<R: std::io::Read + std::os::fd::AsRawFd> super::GatePipe for R {
    fn set_nonblocking(&self) -> io::Result<()> {
        // SAFETY: fcntl changes only the status flags on our owned pipe descriptor.
        let fd = self.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: same live descriptor; preserve existing flags and add O_NONBLOCK.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn read_available(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        std::io::Read::read(self, bytes)
    }
}

// Run the vendored dependency's real PTY regressions in the normal host test
// target too: Cargo cannot select a patched non-workspace dependency's tests.
/// Passwd-database home of the current uid (not `$HOME`).
pub(crate) fn account_home() -> Option<std::path::PathBuf> {
    nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|u| u.dir)
}

/// Stable account identity for local audit records.
pub(crate) fn current_actor_identity() -> Option<String> {
    Some(format!("uid {}", nix::unistd::geteuid().as_raw()))
}

#[cfg(test)]
mod termwiz_regression {
    use std::os::fd::AsRawFd;
    use termwiz::caps::{Capabilities, ProbeHints};
    use termwiz::input::InputEvent;
    use termwiz::terminal::{Terminal, UnixTerminal};

    mod drop_tests {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/termwiz/src/terminal/unix_drop_tests.rs"
        ));
    }
}

/// Restores the original stderr fd on drop (see [`super::redirect_stderr_to_logfile`]).
///
/// Holds an `OwnedFd` rather than a `RawFd`: nix 0.31 moved the fd API to
/// `AsFd`/`OwnedFd`, and owning it means the saved descriptor is closed by its
/// own `Drop` instead of a hand-written `close` that a early return could skip.
pub struct StderrGuard {
    saved: std::os::fd::OwnedFd,
}

impl Drop for StderrGuard {
    fn drop(&mut self) {
        // Restore fd 2 from the copy; `saved` then closes itself.
        nix::unistd::dup2_stderr(&self.saved).ok(); // best-effort: stderr restore in Drop: failure cannot unwind (crash path)
    }
}

impl StderrGuard {
    /// Hand the panic hook a dup of the ORIGINAL (pre-redirect) stderr so its
    /// one-line crash notice reaches the user's terminal even though fd 2 now
    /// points at the log file. The hook handles write errors directly.
    pub fn register_crash_notice(&self) {
        if let Ok(fd) = nix::unistd::dup(&self.saved) {
            thegn_core::log_trace::register_crash_notice(std::fs::File::from(fd));
        }
    }
}

/// A panic-safe terminal restorer: an owned nonblocking fd to the controlling
/// terminal plus the saved *cooked* termios captured before raw mode.
/// [`TerminalRestore::restore`] makes one best-effort nonblocking teardown
/// write, then restores termios with `tcsetattr`, so the panic hook cannot wait
/// for terminal output while the original panic is unwinding.
///
/// The termios is stored as the raw `libc::termios` (a plain `Copy` C struct)
/// rather than nix's `Termios`, whose internal `RefCell` is not `Sync` and so
/// could not be shared into the `Fn() + Send + Sync` restore callback.
pub struct TerminalRestore {
    tty: std::os::fd::OwnedFd,
    cooked: libc::termios,
}

impl TerminalRestore {
    pub fn restore(&self) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // Mouse reporting and Shift bypass off (1006/1002, >0s), autowrap back
        // on (?7h), reset modifyOtherKeys (>4m), pop the kitty keyboard flags (<u), cursor
        // visible (?25h), leave the alternate screen (?1049l) — the same
        // teardown the normal path writes — then restore cooked mode from the
        // saved termios directly on the tty fd.
        //
        // `\x1b[>4m` is XTMODKEYS with the value omitted, which resets the
        // resource to the terminal's initial value. Without it a panic leaves
        // the user's shell in `modifyOtherKeys = 2`, where readline sees CSI-u
        // sequences it cannot parse — the normal path gets this for free from
        // termwiz's `set_cooked_mode()`, the panic path has no termwiz.
        //
        // `\x1b[<u` pops the kitty keyboard stack even though thegn never
        // pushes it (`run.rs`'s keyboard comment says why). That is deliberate:
        // popping an empty stack is a documented no-op in the kitty spec, and
        // it is defensive against an inner app that pushed flags and died
        // without popping them. Leave the bytes.
        const SEQ: &[u8] =
            b"\x1b[?1006l\x1b[?1002l\x1b[>0s\x1b[?7h\x1b[>4m\x1b[<u\x1b[?25h\x1b[?1049l\x1b[?2004l";
        let write_result = match nix::unistd::write(&self.tty, SEQ) {
            Ok(written) if written == SEQ.len() => Ok(()),
            Ok(_) => Err(std::io::Error::other("short terminal teardown write")),
            Err(error) => Err(std::io::Error::other(error.to_string())),
        };
        // SAFETY: `tcsetattr` on our own controlling-terminal fd with a termios
        // we captured from it. Its error is returned to the hook/teardown caller.
        let cooked_result =
            if unsafe { libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSANOW, &self.cooked) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            };
        write_result.and(cooked_result)
    }
}

/// Capture the controlling terminal's current (cooked) state so the panic hook
/// can restore it. Call BEFORE entering raw mode + the alternate screen. `None`
/// if `/dev/tty` cannot be opened, made nonblocking, or queried (the caller then
/// relies on the normal teardown path).
pub fn capture_terminal_restore() -> Option<TerminalRestore> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    terminal_restore_from(file.into())
}

/// Build a restore handle from an owned controlling-terminal descriptor.
/// Setting `O_NONBLOCK` is safe here because callers supply an independently
/// opened descriptor, not a dup that shares another writer's file description.
pub(crate) fn terminal_restore_from(tty: std::os::fd::OwnedFd) -> Option<TerminalRestore> {
    use std::os::fd::AsRawFd;
    let flags = unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(tty.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return None;
    }
    // SAFETY: `tcgetattr` into a zeroed termios on a valid open fd.
    let mut cooked: libc::termios = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut cooked) };
    if rc != 0 {
        return None;
    }
    Some(TerminalRestore { tty, cooked })
}

#[cfg(all(test, target_os = "linux"))]
mod terminal_teardown_tests {
    use super::terminal_restore_from;
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::mpsc;
    use std::time::Duration;
    use termwiz::caps::{Capabilities, ProbeHints};
    use termwiz::terminal::{Terminal, UnixTerminal};

    fn pty() -> (std::fs::File, std::fs::File) {
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        // SAFETY: openpty returned two fresh descriptors owned by this fixture.
        unsafe {
            (
                std::fs::File::from_raw_fd(master),
                std::fs::File::from_raw_fd(slave),
            )
        }
    }

    #[test]
    fn panic_notice_eio_child_case() {
        if std::env::var_os("THEGN_PANIC_EIO_CHILD").is_none() {
            return;
        }
        // A notice writer whose writes always fail. A PTY master with a closed
        // slave is NOT reliable for this: some kernels buffer the write instead
        // of returning EIO, and the notice then never reaches stderr. A
        // read-only descriptor fails every write (EBADF) on every platform.
        let failing = std::fs::File::open("/dev/null").expect("open /dev/null read-only");
        thegn_core::log_trace::register_crash_notice(failing);
        thegn_core::log_trace::install_panic_hook();
        let outcome = std::panic::catch_unwind(|| {
            panic!("--token panic-secret-sentinel safe");
        });
        assert!(outcome.is_err(), "the original panic must continue");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "panic hook subprocess is isolated test coverage"
    )]
    fn panic_notice_eio_does_not_replace_original_panic() {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "platform::unix::terminal_teardown_tests::panic_notice_eio_child_case",
                "--nocapture",
            ])
            .env("THEGN_PANIC_EIO_CHILD", "1")
            .output()
            .expect("run EIO child");
        assert!(
            output.status.success(),
            "status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("--token ***redacted*** safe"), "{stderr}");
        assert!(!stderr.contains("panic-secret-sentinel"), "{stderr}");
    }

    #[test]
    fn fatal_ui_panic_child_case() {
        if std::env::var_os("THEGN_FATAL_UI_CHILD").is_none() {
            return;
        }
        let restore = super::capture_terminal_restore().expect("controlling tty restore");
        let mut tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .expect("open controlling tty");
        let mut raw = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut raw) }, 0);
        unsafe { libc::cfmakeraw(&mut raw) };
        assert_eq!(
            unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &raw) },
            0
        );
        tty.write_all(b"\x1b[?1049h")
            .expect("enter alternate screen");
        thegn_core::log_trace::register_panic_restore(move || {
            let _ = restore.restore();
        });
        thegn_core::log_trace::install_panic_hook();
        panic!("--token panic-secret-sentinel safe");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "fatal UI behavior is exercised in an isolated child"
    )]
    fn fatal_ui_panic_subprocess_restores_pty_and_exits_101() {
        use std::os::unix::process::CommandExt as _;

        let (mut master, slave) = pty();
        let mut cooked = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut cooked) },
            0
        );
        let child_tty = slave.as_raw_fd();
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("test executable"));
        command
            .args([
                "--exact",
                "platform::unix::terminal_teardown_tests::fatal_ui_panic_child_case",
                "--nocapture",
            ])
            .env("THEGN_FATAL_UI_CHILD", "1")
            .stdin(slave.try_clone().expect("clone pty slave"))
            .stdout(slave.try_clone().expect("clone pty slave"))
            .stderr(slave.try_clone().expect("clone pty slave"));
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(child_tty, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let status = command.status().expect("run fatal UI child");
        assert_eq!(status.code(), Some(101), "fatal UI panic exit code");
        let mut restored = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut restored) },
            0
        );
        assert_eq!(
            cooked.c_lflag, restored.c_lflag,
            "cooked local flags restored"
        );
        assert_eq!(
            cooked.c_iflag, restored.c_iflag,
            "cooked input flags restored"
        );

        let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let mut output = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match master.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => output.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("read pty output: {error}"),
            }
        }
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?1049l"));
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?2004l"));
        assert!(output.windows(6).any(|bytes| bytes == b"\x1b[?25h"));
        assert!(
            output
                .windows(b"--token ***redacted*** safe".len())
                .any(|bytes| bytes == b"--token ***redacted*** safe")
        );
        assert!(
            !output
                .windows(b"panic-secret-sentinel".len())
                .any(|bytes| bytes == b"panic-secret-sentinel")
        );
    }

    #[test]
    fn contained_ui_panic_child_case() {
        if std::env::var_os("THEGN_CONTAINED_UI_CHILD").is_none() {
            return;
        }
        let restore = super::capture_terminal_restore().expect("controlling tty restore");
        let mut tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .expect("open controlling tty");
        let mut raw = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut raw) }, 0);
        unsafe { libc::cfmakeraw(&mut raw) };
        assert_eq!(
            unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &raw) },
            0
        );
        tty.write_all(b"\x1b[?1049h")
            .expect("enter alternate screen");
        thegn_core::log_trace::register_panic_restore(move || {
            let _ = restore.restore();
        });
        thegn_core::log_trace::install_panic_hook();
        let result: std::thread::Result<()> = thegn_core::log_trace::contain_panic(|| {
            panic!("contained");
        });
        assert!(result.is_err());
        tty.write_all(b"CHILD-STILL-RAW\n").expect("write marker");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "contained UI behavior is exercised in an isolated child"
    )]
    fn contained_ui_panic_subprocess_leaves_pty_raw_and_silent() {
        use std::os::unix::process::CommandExt as _;

        let (mut master, slave) = pty();
        let child_tty = slave.as_raw_fd();
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("test executable"));
        command
            .args([
                "--exact",
                "platform::unix::terminal_teardown_tests::contained_ui_panic_child_case",
                "--nocapture",
            ])
            .env("THEGN_CONTAINED_UI_CHILD", "1")
            .stdin(slave.try_clone().expect("clone pty slave"))
            .stdout(slave.try_clone().expect("clone pty slave"))
            .stderr(slave.try_clone().expect("clone pty slave"));
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(child_tty, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let status = command.status().expect("run contained UI child");
        assert_eq!(status.code(), Some(0), "contained UI panic exit code");
        let mut after = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut after) }, 0);
        assert_eq!(
            after.c_lflag & libc::ICANON,
            0,
            "terminal must stay raw after a contained panic"
        );

        let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let mut output = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            match master.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => output.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("read pty output: {error}"),
            }
        }
        let has = |needle: &[u8]| output.windows(needle.len()).any(|bytes| bytes == needle);
        assert!(!has(b"\x1b[?1049l"), "alt screen must not be left");
        assert!(!has(b"thegn crashed"), "no crash notice");
        assert!(has(b"CHILD-STILL-RAW"));
    }

    fn slave_path(slave: &std::fs::File) -> std::path::PathBuf {
        std::fs::read_link(format!("/proc/self/fd/{}", slave.as_raw_fd())).unwrap()
    }

    fn fill_output(slave: &std::fs::File) {
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(slave_path(slave))
            .unwrap();
        let chunk = [b'x'; 4096];
        loop {
            match writer.write(&chunk) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("filling pty output: {error}"),
            }
        }
    }

    fn bounded_call(call: impl FnOnce() + Send + 'static) {
        let (send, receive) = mpsc::channel();
        let worker = call;
        let _handle = thegn_core::thread_name::try_spawn_named("thegn-test-tty", move || {
            worker();
            send.send(()).unwrap();
        })
        .unwrap();
        assert!(
            receive.recv_timeout(Duration::from_secs(5)).is_ok(),
            "terminal teardown blocked on a full pty"
        );
    }

    #[test]
    fn restore_returns_promptly_on_a_full_tty_and_restores_cooked_termios() {
        let (_master, slave) = pty();
        let restore_fd: std::os::fd::OwnedFd = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(slave_path(&slave))
            .unwrap()
            .into();
        let restore = terminal_restore_from(restore_fd).unwrap();
        let mut raw = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut raw) }, 0);
        let cooked = raw;
        unsafe { libc::cfmakeraw(&mut raw) };
        assert_eq!(
            unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw) },
            0
        );
        fill_output(&slave);
        bounded_call(move || {
            let _ = restore.restore();
        });
        let mut restored = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut restored) },
            0
        );
        assert_eq!(cooked.c_lflag, restored.c_lflag);
        assert_eq!(cooked.c_iflag, restored.c_iflag);
    }

    #[test]
    fn release_terminal_with_raw_restore_skips_the_blocking_termwiz_cleanup() {
        let (_master, slave) = pty();
        let caps = Capabilities::new_with_hints(ProbeHints::default()).unwrap();
        let mut terminal = UnixTerminal::new_with(caps, &slave, &slave).unwrap();
        terminal.set_raw_mode().unwrap();
        let buf = termwiz::terminal::buffered::BufferedTerminal::new(terminal).unwrap();
        fill_output(&slave);
        bounded_call(move || crate::frame_write::release_terminal(buf, true));
    }

    #[test]
    fn release_terminal_without_raw_restore_runs_termwiz_cleanup() {
        let (mut master, slave) = pty();
        let before = unsafe {
            let mut value = std::mem::zeroed::<libc::termios>();
            assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut value), 0);
            value
        };
        let caps = Capabilities::new_with_hints(ProbeHints::default()).unwrap();
        let mut terminal = UnixTerminal::new_with(caps, &slave, &slave).unwrap();
        terminal.set_raw_mode().unwrap();
        let buf = termwiz::terminal::buffered::BufferedTerminal::new(terminal).unwrap();
        let master_fd = master.as_raw_fd();
        let flags = unsafe { libc::fcntl(master_fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let (stop_send, stop_receive) = mpsc::channel();
        let _reader = thegn_core::thread_name::try_spawn_named("thegn-test-tty", move || {
            let mut bytes = [0_u8; 4096];
            loop {
                if stop_receive.try_recv().is_ok() {
                    break;
                }
                match master.read(&mut bytes) {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now()
                    }
                    Err(_) => break,
                }
            }
        })
        .unwrap();
        let (done_send, done_receive) = mpsc::channel();
        let _worker = thegn_core::thread_name::try_spawn_named("thegn-test-tty", move || {
            crate::frame_write::release_terminal(buf, false);
            done_send.send(()).unwrap();
        })
        .unwrap();
        assert!(done_receive.recv_timeout(Duration::from_secs(5)).is_ok());
        stop_send.send(()).unwrap();
        let mut after = unsafe { std::mem::zeroed::<libc::termios>() };
        assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut after) }, 0);
        assert_eq!(before.c_lflag, after.c_lflag);
        assert_eq!(before.c_iflag, after.c_iflag);
    }

    #[test]
    fn restore_writes_alternate_screen_and_bracketed_paste_resets() {
        let (mut master, slave) = pty();
        let restore_fd: std::os::fd::OwnedFd = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(slave_path(&slave))
            .unwrap()
            .into();
        let restore = terminal_restore_from(restore_fd).unwrap();
        let master_fd = master.as_raw_fd();
        let flags = unsafe { libc::fcntl(master_fd, libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe { libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let (stop_send, stop_receive) = mpsc::channel();
        let (bytes_send, bytes_receive) = mpsc::channel();
        let _reader = thegn_core::thread_name::try_spawn_named("thegn-test-tty", move || {
            let mut bytes = [0_u8; 4096];
            let mut output = Vec::new();
            loop {
                if stop_receive.try_recv().is_ok() {
                    loop {
                        match master.read(&mut bytes) {
                            Ok(count) => output.extend_from_slice(&bytes[..count]),
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(error) => panic!("reading pty output: {error}"),
                        }
                    }
                    bytes_send.send(output).unwrap();
                    break;
                }
                match master.read(&mut bytes) {
                    Ok(count) => output.extend_from_slice(&bytes[..count]),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::yield_now()
                    }
                    Err(error) => panic!("reading pty output: {error}"),
                }
            }
        })
        .unwrap();

        restore.restore().expect("terminal restore succeeds");
        stop_send.send(()).unwrap();
        let output = bytes_receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?1049l"));
        assert!(output.windows(8).any(|bytes| bytes == b"\x1b[?2004l"));
        assert!(
            output
                .windows(b"\x1b[>0s".len())
                .any(|bytes| bytes == b"\x1b[>0s")
        );
    }
}

/// Point fd 2 at `file`, saving the original for the guard's `Drop`.
pub(super) fn redirect_stderr_to(file: std::fs::File) -> Option<StderrGuard> {
    let saved = nix::unistd::dup(std::io::stderr()).ok()?;
    if nix::unistd::dup2_stderr(&file).is_err() {
        // `saved` drops here, closing the copy we no longer need.
        return None;
    }
    Some(StderrGuard { saved })
}

/// Is a process with this pid alive (signal-0 probe)?
///
/// `EPERM` means the process exists but belongs to another user, so it counts
/// as alive: callers reclaim locks and rows on "dead", and must never reclaim
/// state a live foreign-uid process still holds.
pub fn pid_alive(pid: i64) -> bool {
    pid > 0
        && pid <= i64::from(i32::MAX)
        && signal_probe_means_alive(nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            None,
        ))
}

/// Map a signal-0 probe result to liveness: only `ESRCH` (and other errors
/// that say nothing about existence) read as dead; `EPERM` is a live process.
fn signal_probe_means_alive(result: nix::Result<()>) -> bool {
    matches!(result, Ok(()) | Err(nix::errno::Errno::EPERM))
}

#[cfg(test)]
mod pid_alive_tests {
    use super::{pid_alive, signal_probe_means_alive};
    use nix::errno::Errno;

    #[test]
    fn eperm_probe_is_a_live_process_of_another_user() {
        assert!(signal_probe_means_alive(Ok(())));
        assert!(signal_probe_means_alive(Err(Errno::EPERM)));
        assert!(!signal_probe_means_alive(Err(Errno::ESRCH)));
    }

    #[test]
    fn init_is_alive_whether_or_not_we_may_signal_it() {
        // Unprivileged, `kill(1, 0)` is `EPERM`; as root it succeeds. Either
        // way pid 1 exists for the lifetime of the test.
        assert!(pid_alive(1));
    }
}

/// Read Linux's process-start identity (`/proc/<pid>/stat`, field 22).
///
/// The `comm` field is parenthesized and may contain spaces or `)`, so parse
/// the numeric fields only after the final closing parenthesis. A missing or
/// malformed identity is an intentional fail-closed result.
pub fn proxy_process_start_time(pid: u32) -> Option<u64> {
    checked_positive_pid(pid)?;
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_proc_start_time(&stat)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
pub(super) fn parse_proc_start_time(stat: &str) -> Option<u64> {
    // Field 3 (state) is the first token after field 2 (comm); field 22 is
    // therefore token 19 in this suffix.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

// The fixture reaps (`Child::wait`) are a blocking child wait, banned in this
// crate so the event loop can never stall on a subprocess. A unit test provably
// never runs on the loop, and leaving a killed `sleep` unreaped would leak a
// zombie for the rest of the test binary.
#[expect(clippy::disallowed_methods)]
#[cfg(all(test, target_os = "linux"))]
mod proxy_pid_tests {
    use super::*;

    #[test]
    fn parses_start_time_after_a_parenthesized_comm_with_spaces_and_parens() {
        let suffix = std::iter::once("S")
            .chain(std::iter::repeat_n("0", 18))
            .chain(std::iter::once("987654"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            parse_proc_start_time(&format!("7 (proxy ) with spaces) {suffix}")),
            Some(987654)
        );
    }

    #[test]
    fn invalid_proc_stat_and_missing_identity_fail_closed() {
        assert_eq!(parse_proc_start_time("7 (proxy) S too-short"), None);
        assert_eq!(proxy_process_start_time(0), None);
        assert!(!pid_alive(i64::from(u32::MAX)));
        assert!(!terminate_proxy_pid(u32::MAX, Some(1)));
        assert!(!terminate_proxy_pid(0, Some(1)));
    }

    #[test]
    fn mismatched_start_time_leaves_live_fixture_untouched() {
        let mut fixture = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn harmless fixture");
        let pid = fixture.id();
        let actual = proxy_process_start_time(pid).expect("fixture identity");
        assert!(!terminate_proxy_pid(pid, Some(actual.saturating_add(1))));
        assert!(pid_alive(i64::from(pid)));
        let _ = fixture.kill();
        let _ = fixture.wait();
    }

    #[test]
    fn matching_start_time_allows_term_for_the_expected_fixture() {
        let mut fixture = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn harmless fixture");
        let pid = fixture.id();
        let actual = proxy_process_start_time(pid).expect("fixture identity");
        assert!(terminate_proxy_pid(pid, Some(actual)));
        let _ = fixture.wait();
    }

    #[test]
    fn vanished_fixture_is_not_signalled() {
        let mut fixture = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn harmless fixture");
        let pid = fixture.id();
        let expected = proxy_process_start_time(pid).expect("fixture identity");
        let _ = fixture.kill();
        let _ = fixture.wait();
        assert!(!terminate_proxy_pid(pid, Some(expected)));
    }
}

#[cfg(test)]
mod pty_owner_tests {
    use super::*;
    use crate::pane_pty::PtyProcessOwner;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Debug)]
    struct CountedChild {
        child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
        waits: std::sync::Arc<AtomicUsize>,
    }

    impl portable_pty::ChildKiller for CountedChild {
        fn kill(&mut self) -> std::io::Result<()> {
            self.child
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .kill()
        }

        fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
            Box::new(self.clone())
        }
    }

    impl portable_pty::Child for CountedChild {
        fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
            Ok(None)
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "test double: counting the reaps of a fixture child the test spawned itself"
        )]
        fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
            self.waits.fetch_add(1, Ordering::SeqCst);
            let status = self
                .child
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .wait()?;
            Ok(portable_pty::ExitStatus::with_exit_code(
                status.code().unwrap_or(1) as u32,
            ))
        }

        fn process_id(&self) -> Option<u32> {
            Some(
                self.child
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .id(),
            )
        }
    }

    #[test]
    fn concurrent_teardown_reaps_only_the_owned_child_group() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let child_pid_file = dir.path().join("grandchild.pid");
        let script = format!(
            "trap '' TERM; (trap '' TERM; exec sleep 60) & echo $! > {}; wait",
            child_pid_file.display()
        );
        let mut command = std::process::Command::new("sh");
        command.args(["-c", &script]).process_group(0);
        let child = command.spawn().expect("spawn owned process group");
        let pid = child.id();
        assert!(pid > 0 && pid <= i32::MAX as u32);
        // The test may signal only the process group created for this fixture.
        assert_eq!(unsafe { libc::getpgid(pid as i32) }, pid as i32);
        let owner = PtyProcessOwner::new(Box::new(child), Some(GroupHandle::from_pid(pid as i32)));
        let owner2 = owner.clone();

        // 30s, plus an explicit assertion that the file actually arrived.
        //
        // This loop exits either on the file appearing OR on the deadline, and
        // the `read_to_string` below then panicked with "grandchild pid
        // published" — which reads as a teardown failure when it is really the
        // fixture shell not having started yet. Observed failing once in three
        // runs at load 13, and again inside the land gate, which is the most
        // loaded moment there is. What this test asserts is how concurrent
        // teardown resolves, so waiting longer costs nothing when healthy.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !child_pid_file.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            child_pid_file.exists(),
            "the fixture shell never published a grandchild pid within 30s — that \
             is a load problem in the fixture, not a teardown failure"
        );
        let grandchild: u32 = std::fs::read_to_string(&child_pid_file)
            .expect("grandchild pid published")
            .trim()
            .parse()
            .expect("numeric grandchild pid");
        assert!(pid_alive(i64::from(grandchild)));

        let a = std::thread::spawn(move || owner.terminate_and_reap());
        let b = std::thread::spawn(move || owner2.terminate_and_reap());
        let first = a.join().expect("first teardown thread");
        let second = b.join().expect("second teardown thread");
        // The fixture ignores TERM, so it is force-killed — it does NOT exit 0,
        // and pinning a particular code would pin the shell's signal-reporting
        // convention rather than anything this code decides. The property under
        // test is that concurrent teardowns resolve through the one owner: both
        // observe a status, and both observe the SAME one.
        assert!(first.is_some(), "first teardown observed no status");
        assert_eq!(
            first, second,
            "concurrent teardowns disagreed on the status"
        );

        assert!(!pid_alive(i64::from(pid)));
        // `pid_alive` is `kill(pid, 0)`, which SUCCEEDS for a zombie. SIGKILL is
        // asynchronous, and once we reap the group leader the grandchild is
        // reparented to init — so it lingers as a zombie until init reaps it.
        // Asserting immediately therefore races the kernel rather than the code.
        // Poll for the pid to disappear, with a bounded deadline: this waits for
        // an observable state change, which is not the same as padding a test
        // with a sleep.
        assert!(
            awaited_death(i64::from(grandchild)),
            "the surviving grandchild was not reaped after the group kill"
        );
    }

    /// Wait up to two seconds for `pid` to stop existing (not merely to stop
    /// running — see the note at the call site about zombies).
    fn awaited_death(pid: i64) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if !pid_alive(pid) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        !pid_alive(pid)
    }

    #[test]
    fn natural_exit_racing_kill_is_owned_and_reaped_once() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "exit 0"]).process_group(0);
        let child = command.spawn().expect("spawn isolated race fixture");
        let pid = child.id();
        assert!(pid > 0 && pid <= i32::MAX as u32);
        // The test may signal only the process group created for this fixture.
        assert_eq!(unsafe { libc::getpgid(pid as i32) }, pid as i32);
        // Observe natural exit without reaping: the owner must still hold the
        // child as the process-group identity anchor until teardown completes.
        let mut exited = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        let wait_result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut exited,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(wait_result, 0, "fixture child reached natural exit");

        let waits = std::sync::Arc::new(AtomicUsize::new(0));
        let owner = PtyProcessOwner::new(
            Box::new(CountedChild {
                child: std::sync::Arc::new(std::sync::Mutex::new(child)),
                waits: waits.clone(),
            }),
            Some(GroupHandle::from_pid(pid as i32)),
        );
        let killer_owner = owner.clone();
        let exit_owner = owner.clone();
        let start = std::sync::Arc::new(std::sync::Barrier::new(3));
        let killer_start = start.clone();
        let exit_start = start.clone();
        let killer = std::thread::spawn(move || {
            killer_start.wait();
            killer_owner.terminate_and_reap()
        });
        let natural_exit = std::thread::spawn(move || {
            exit_start.wait();
            exit_owner.terminate_and_reap()
        });
        start.wait();

        assert_eq!(killer.join().expect("Kill teardown thread"), Some(0));
        assert_eq!(
            natural_exit.join().expect("natural Exit teardown thread"),
            Some(0)
        );
        assert_eq!(waits.load(Ordering::SeqCst), 1, "child reaped exactly once");
        assert!(!pid_alive(i64::from(pid)));
    }
}

fn checked_positive_pid(pid: u32) -> Option<nix::unistd::Pid> {
    (pid != 0 && pid <= i32::MAX as u32).then(|| nix::unistd::Pid::from_raw(pid as i32))
}

/// SIGKILL a child the calling test still owns. True when the signal was sent.
#[cfg(test)]
pub(crate) fn kill_test_child(pid: u32) -> bool {
    checked_positive_pid(pid)
        .is_some_and(|pid| nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).is_ok())
}

/// Send SIGTERM only when the current process has the recorded start identity.
/// The range check happens before the `u32 -> i32` conversion, and identity is
/// re-read in this seam immediately before the syscall. No process-group
/// semantics are reachable from stored state.
pub fn terminate_proxy_pid(pid: u32, expected_start_time: Option<u64>) -> bool {
    let raw_pid = pid;
    let Some(pid) = checked_positive_pid(raw_pid) else {
        return false;
    };
    let Some(expected) = expected_start_time else {
        return false;
    };
    if proxy_process_start_time(raw_pid) != Some(expected) {
        return false;
    }
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).is_ok()
}

/// Deliver `sig` to `pid` after the caller's identity check, surfacing the
/// outcome. Unlike the legacy best-effort termination helper, the result is
/// returned rather than swallowed, so the monitor's Processes tab can
/// show a `no such process` / `permission denied` failure instead of pretending
/// the signal landed. Refuses pid 0 (`kill(0, …)` would hit the whole process
/// group — never the intent of a single-row action).
pub fn signal_pid(pid: u32, sig: super::ProcSignal) -> Result<(), String> {
    use nix::errno::Errno;
    // Guard the `as i32` below: pid 0 is the caller's process group, and any pid
    // past `i32::MAX` casts to a NEGATIVE i32 — `kill(-N, …)` signals a whole
    // process group. Neither is ever a single-process target, and a real Linux
    // pid never exceeds `i32::MAX`, so both are refused outright.
    let Some(pid) = checked_positive_pid(pid) else {
        return Err("invalid pid".into());
    };
    let signal = match sig {
        super::ProcSignal::Terminate => nix::sys::signal::Signal::SIGTERM,
        super::ProcSignal::Kill => nix::sys::signal::Signal::SIGKILL,
        super::ProcSignal::Hangup => nix::sys::signal::Signal::SIGHUP,
        super::ProcSignal::Interrupt => nix::sys::signal::Signal::SIGINT,
        super::ProcSignal::Stop => nix::sys::signal::Signal::SIGSTOP,
        super::ProcSignal::Continue => nix::sys::signal::Signal::SIGCONT,
    };
    nix::sys::signal::kill(pid, signal).map_err(|e| match e {
        Errno::ESRCH => "no such process".to_string(),
        Errno::EPERM => "permission denied".to_string(),
        other => other.to_string(),
    })
}

/// Create a new file readable/writable only by the owner (mode `0600`).
/// Session recordings are terminal output and can contain secrets echoed by
/// tools, so their `.cast` files must never be group/world readable. Existing
/// paths are rejected so open readers of an old recording cannot observe new
/// terminal output through the same inode.
#[cfg(test)]
pub fn create_private_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    Ok(file)
}

/// Create a new owner-only file without replacing an existing path.
pub fn create_private_file_new(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Whether a terminal input error means the terminal has been lost.
pub fn terminal_input_error_is_lost(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::UnexpectedEof || error.raw_os_error() == Some(libc::EIO)
}

#[cfg(test)]
mod terminal_input_error_tests {
    #[test]
    fn eio_marks_terminal_input_as_lost() {
        let error = std::io::Error::from_raw_os_error(libc::EIO);
        assert!(super::terminal_input_error_is_lost(&error));
    }
}

/// Whether a Unix-domain socket currently accepts a connection.
pub fn unix_socket_live(path: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

/// Open (creating, mode `0600`, never truncating) an advisory-lock file.
pub fn open_lock_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

/// Restrict a directory to owner-only access and preserve any chmod failure for
/// callers that need to report an incomplete security boundary.
pub fn restrict_dir_owner_only_checked(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

/// Publish a shell wrapper atomically and make both the staged and published
/// file owner-executable. The portable caller owns the script contents; this
/// seam owns Unix mode bits.
pub(crate) fn publish_private_executable(
    temporary: &std::path::Path,
    path: &std::path::Path,
    contents: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    // Only a staging file this call created may be removed. A pre-existing
    // `temporary` is a stale leftover or a concurrent publisher's live staging
    // file; neither can be proven abandoned here, so leave it alone and stage
    // under a sibling name unique to this process instead.
    let (mut file, staged) = create_private_staging(temporary)?;
    let result = (|| {
        file.write_all(contents)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        drop(file);
        std::fs::rename(&staged, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
}

/// Sibling staging names tried after `temporary` itself already exists.
const PUBLISH_STAGING_ATTEMPTS: u32 = 16;

/// Exclusively create a mode-`0700` staging file at `temporary`, or at a
/// `<temporary>.<pid>.<random>` sibling when that name is taken. The returned
/// path is always one this call created.
fn create_private_staging(
    temporary: &std::path::Path,
) -> std::io::Result<(std::fs::File, std::path::PathBuf)> {
    use std::os::unix::fs::OpenOptionsExt;
    let open = |candidate: &std::path::Path| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(candidate)
    };
    let mut last = match open(temporary) {
        Ok(file) => return Ok((file, temporary.to_path_buf())),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => error,
        Err(error) => return Err(error),
    };
    for _ in 0..PUBLISH_STAGING_ATTEMPTS {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(|error| {
            std::io::Error::other(format!("generate private staging name: {error}"))
        })?;
        let mut name = temporary.as_os_str().to_os_string();
        name.push(format!(".{}.", std::process::id()));
        for byte in nonce {
            name.push(format!("{byte:02x}"));
        }
        let candidate = std::path::PathBuf::from(name);
        match open(&candidate) {
            Ok(file) => return Ok((file, candidate)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => last = error,
            Err(error) => return Err(error),
        }
    }
    Err(last)
}

#[cfg(test)]
mod publish_private_executable_tests {
    use super::{PUBLISH_STAGING_ATTEMPTS, publish_private_executable};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn existing_staging_file_is_kept_and_publish_still_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let temporary = dir.path().join("tool.staged");
        let path = dir.path().join("tool");
        std::fs::write(&temporary, b"another writer").unwrap();

        publish_private_executable(&temporary, &path, b"#!/bin/sh\nexit 0\n").unwrap();

        assert_eq!(std::fs::read(&temporary).unwrap(), b"another writer");
        assert_eq!(std::fs::read(&path).unwrap(), b"#!/bin/sh\nexit 0\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            leftovers.len(),
            2,
            "only the foreign file and the target: {leftovers:?}"
        );
    }

    #[test]
    fn occupied_staging_names_are_kept_and_publish_uses_a_fresh_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let temporary = dir.path().join("tool.staged");
        let path = dir.path().join("tool");
        let occupied = std::iter::once(temporary.clone())
            .chain((1..=PUBLISH_STAGING_ATTEMPTS).map(|attempt| {
                std::path::PathBuf::from(format!(
                    "{}.{}.{}",
                    temporary.display(),
                    std::process::id(),
                    attempt
                ))
            }))
            .collect::<Vec<_>>();
        for (index, candidate) in occupied.iter().enumerate() {
            std::fs::write(candidate, format!("foreign staging {index}")).unwrap();
        }

        publish_private_executable(&temporary, &path, b"#!/bin/sh\nexit 0\n").unwrap();

        for (index, candidate) in occupied.iter().enumerate() {
            assert_eq!(
                std::fs::read(candidate).unwrap(),
                format!("foreign staging {index}").as_bytes()
            );
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"#!/bin/sh\nexit 0\n");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), occupied.len() + 1);
    }

    #[test]
    fn failed_publish_removes_only_the_staging_file_it_created() {
        let dir = tempfile::tempdir().unwrap();
        let temporary = dir.path().join("tool.staged");
        // A non-empty directory at the target makes the final rename fail.
        let path = dir.path().join("tool");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("occupant"), b"x").unwrap();

        assert!(publish_private_executable(&temporary, &path, b"script").is_err());
        assert!(!temporary.exists(), "own staging file is cleaned up");

        std::fs::write(&temporary, b"another writer").unwrap();
        assert!(publish_private_executable(&temporary, &path, b"script").is_err());
        assert_eq!(std::fs::read(&temporary).unwrap(), b"another writer");
        let entries = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(entries, 2, "no sibling staging file is left behind");
    }
}

/// Report the native identity and filesystem hardening behind a Unix-domain
/// local control endpoint.
pub(crate) fn local_control_security(path: &std::path::Path) -> super::LocalControlSecurity {
    let (hardening, error) = if path.exists() {
        match thegn_svc::ipc::control_endpoint_hardening(path) {
            Ok(()) => ("ok", None),
            Err(error) => ("failed", Some(error.to_string())),
        }
    } else {
        ("endpoint-not-running", None)
    };
    super::LocalControlSecurity {
        auth: "same-euid-or-token",
        peer_identity: "native-effective-uid",
        hardening,
        error,
    }
}

/// Open an existing path without following a symlink in its final component.
/// Callers must validate the returned handle's metadata before consuming it.
pub fn open_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        // A metadata check after `open` is too late for FIFOs: opening one for
        // reading can block forever before the caller can reject it as a
        // non-regular file. `O_NONBLOCK` is inert for regular files and keeps
        // hostile/racy special files on the normal error path.
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
}

/// Pin a CLI file identity while following ordinary executable symlinks.
/// Reject replacement with a special file without blocking on FIFO input.
pub(crate) fn open_capability_identity(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(
            "capability identity is not a regular file",
        ));
    }
    Ok(file)
}

/// Directory-identity opening for automatic cleanup; callers verify type.
pub fn open_directory_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
}

/// Open a cleanup leaf through the retained directory descriptor. The name is
/// a single component supplied by the portable caller; `openat` therefore
/// cannot traverse a replacement parent or an intermediate path.
pub(crate) fn platform_open_cleanup_file_at(
    parent: &std::fs::File,
    _parent_path: &std::path::Path,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes()).map_err(std::io::Error::other)?;
    // SAFETY: `parent` is borrowed for the syscall and `name` is a terminated
    // single path component. A successful descriptor is immediately owned.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

pub(crate) fn platform_cleanup_file_identity(
    file: &std::fs::File,
) -> std::io::Result<super::CleanupFileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok(super::CleanupFileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        links: metadata.nlink(),
    })
}

pub(crate) fn platform_unlink_cleanup_file_at(
    parent: &std::fs::File,
    _parent_path: &std::path::Path,
    name: &std::ffi::OsStr,
    _file: &std::fs::File,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(name.as_bytes()).map_err(std::io::Error::other)?;
    // SAFETY: `parent` is the retained directory descriptor and `name` is a
    // single component; no pathname lookup is performed for the parent.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
pub fn symlink_file_for_test(
    original: &std::path::Path,
    link: &std::path::Path,
) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

/// Restrict a directory to owner-only access (mode `0700`). Best-effort — a
/// failure hardens less but must not stop recording.
pub fn restrict_dir_owner_only(path: &std::path::Path) {
    // best-effort: 0700 is defence-in-depth; the dir is already under the
    // per-profile state root.
    let _ = restrict_dir_owner_only_checked(path); // best-effort: hardening: a failed chmod must never block the caller
}

/// A spawned child's process group — what [`GroupHandle::terminate`] reaps
/// (e.g. a `cargo test` and every test binary it spawned) in one call.
#[derive(Clone)]
pub struct GroupHandle {
    pgid: i32,
}

/// Observe a PTY child's exit without reaping it, keeping its pid pinned until
/// process-group teardown has sent its final signal.
pub(crate) fn pty_process_exited(pid: u32) -> io::Result<bool> {
    if pid == 0 {
        return Ok(false);
    }
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid initializes siginfo on success. WNOWAIT deliberately
    // leaves the child waitable, preventing pid reuse while its group is owned.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful waitid initialized the siginfo structure.
    Ok(unsafe { info.assume_init().si_pid() } != 0)
}

pub(crate) fn pty_child_exited(child: &mut dyn portable_pty::Child) -> io::Result<bool> {
    child.process_id().map_or(Ok(false), pty_process_exited)
}

#[cfg(test)]
mod pty_exit_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: waits on a short-lived test child, never on the event loop"
    )]
    fn exited_pty_leader_stays_waitable_through_final_group_signal() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & exit 23"]);
        let (mut leader, group) = spawn_grouped(&mut command).expect("spawn grouped fixture");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pty_process_exited(leader.id()).expect("probe leader exit") {
            assert!(Instant::now() < deadline, "leader did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(
            !group.is_empty(),
            "background group member should survive leader exit"
        );
        group.terminate();
        group.kill();
        assert!(pty_process_exited(leader.id()).expect("leader remains waitable"));
        let status = leader.wait().expect("reap leader after group teardown");
        assert_eq!(status.code(), Some(23));

        let deadline = Instant::now() + Duration::from_secs(2);
        while !group.is_empty() {
            assert!(
                Instant::now() < deadline,
                "surviving group member was not stopped"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl GroupHandle {
    /// A handle over an already-known pid/pgid — for tests and callers that
    /// track pids themselves (the PTY pane's `Drop` reap, which only ever has
    /// the pid). (On Windows this is also the degraded no-job path, so it's
    /// part of the seam's shared API.)
    pub fn from_pid(pid: i32) -> Self {
        Self { pgid: pid }
    }

    /// Best-effort `SIGTERM` to the whole group.
    pub fn terminate(&self) {
        // best-effort: signal: the process may already be gone
        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(self.pgid),
            nix::sys::signal::Signal::SIGTERM,
        )
        .ok();
    }
    /// Forcefully terminate the whole process group.
    pub fn kill(&self) {
        // best-effort: signal: the process may already be gone
        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(self.pgid),
            nix::sys::signal::Signal::SIGKILL,
        )
        .ok();
    }

    /// Relinquish ownership without signalling the group. Unix groups have no
    /// kill-on-drop behavior, so dropping this handle already detaches them.
    pub fn detach(&self) -> bool {
        true
    }

    /// Whether the owned process group has no live members. This is an
    /// observation only; the handle never signals by a potentially reused ID.
    pub fn is_empty(&self) -> bool {
        let probe = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(self.pgid), None);
        matches!(probe, Err(nix::errno::Errno::ESRCH))
    }

    /// Gate cleanup may treat a conclusively observed zombie-only Linux group
    /// as drained because those members can no longer use the workspace.
    pub(crate) fn gate_group_is_drained(&self) -> bool {
        if self.is_empty() {
            return true;
        }
        #[cfg(target_os = "linux")]
        if let Some(has_live_members) = linux_group_has_live_members(self.pgid) {
            return !has_live_members;
        }
        false
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn set_pty_group_stopped(group: &GroupHandle, stopped: bool) -> io::Result<()> {
    let _ = (group, stopped);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "PTY process-tree suspension requires Linux procfs ownership checks",
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn set_pty_group_stopped(group: &GroupHandle, stopped: bool) -> io::Result<()> {
    let signal = if stopped {
        nix::sys::signal::Signal::SIGSTOP
    } else {
        nix::sys::signal::Signal::SIGCONT
    };
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group.pgid), signal).map_err(|error| {
        if error == nix::errno::Errno::ESRCH {
            io::Error::new(io::ErrorKind::NotFound, error)
        } else {
            io::Error::from(error)
        }
    })?;
    if stopped && !linux_process_tree_stays_in_group(group.pgid) {
        // The shell is now stopped, so it cannot fork while we verify that
        // every live descendant is covered by the same signal boundary.
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(group.pgid),
            nix::sys::signal::Signal::SIGCONT,
        );
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "PTY shell has descendants outside its owned process group",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn linux_process_tree_stays_in_group(pgid: i32) -> bool {
    if linux_proc_mount_hides_processes().unwrap_or(true) {
        return false;
    }
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    let mut rows = Vec::new();
    for process in processes {
        let Ok(process) = process else {
            return false;
        };
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let stat = match std::fs::read(process.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        };
        let Some((parent, process_group, state)) = linux_process_parent_group(&stat) else {
            return false;
        };
        if state != 'Z' && state != 'X' {
            rows.push((pid, parent, process_group));
        }
    }
    let Some((leader, _, _)) = rows
        .iter()
        .find(|(pid, _, process_group)| *pid == pgid && *process_group == pgid)
    else {
        return false;
    };
    let mut descendants = vec![*leader];
    let mut index = 0;
    while index < descendants.len() {
        let parent = descendants[index];
        for (pid, ppid, process_group) in &rows {
            if *ppid == parent {
                if *process_group != pgid {
                    return false;
                }
                if !descendants.contains(pid) {
                    descendants.push(*pid);
                }
            }
        }
        index += 1;
    }
    true
}

#[cfg(target_os = "linux")]
fn linux_process_parent_group(stat: &[u8]) -> Option<(i32, i32, char)> {
    let close = stat.iter().rposition(|byte| *byte == b')')?;
    let fields = stat
        .get(close + 1..)?
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .collect::<Vec<_>>();
    Some((
        std::str::from_utf8(fields.get(1)?).ok()?.parse().ok()?,
        std::str::from_utf8(fields.get(2)?).ok()?.parse().ok()?,
        *fields.first()?.first()? as char,
    ))
}

/// `killpg(..., 0)` includes zombies, which may remain after their parent was
/// reaped when PID 1 does not promptly reap orphans. Linux procfs lets us
/// distinguish those dead members from processes that can still use the group.
#[cfg(target_os = "linux")]
fn linux_group_has_live_members(pgid: i32) -> Option<bool> {
    // `/proc` must report process groups in the same PID namespace as killpg.
    let self_stat = std::fs::read("/proc/self/stat").ok()?;
    let (self_group, _) = linux_process_group_state(&self_stat)?;
    // SAFETY: getpgrp has no preconditions and does not access memory.
    if self_group != unsafe { libc::getpgrp() } {
        return None;
    }
    if linux_proc_mount_hides_processes()? {
        return None;
    }
    let processes = std::fs::read_dir("/proc").ok()?;
    for process in processes {
        let process = process.ok()?;
        if process.file_name().to_str()?.parse::<u32>().is_err() {
            continue;
        }
        let tasks = match std::fs::read_dir(process.path().join("task")) {
            Ok(tasks) => tasks,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for task in tasks {
            let task = task.ok()?;
            if task.file_name().to_str()?.parse::<u32>().is_err() {
                continue;
            }
            let stat = match std::fs::read(task.path().join("stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            let (process_group, state) = linux_process_group_state(&stat)?;
            if linux_state_is_live_member(pgid, process_group, state) {
                return Some(true);
            }
        }
    }
    Some(false)
}

#[cfg(target_os = "linux")]
fn linux_proc_mount_hides_processes() -> Option<bool> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    for line in mountinfo.lines() {
        let mut fields = line.split_whitespace();
        let _mount_id = fields.next()?;
        let _parent_id = fields.next()?;
        let _device = fields.next()?;
        let _root = fields.next()?;
        let mountpoint = fields.next()?;
        let _mount_options = fields.next()?;
        fields.find(|field| *field == "-")?;
        let filesystem = fields.next()?;
        let _source = fields.next()?;
        let super_options = fields.next()?;
        if mountpoint == "/proc" && filesystem == "proc" {
            return Some(proc_super_options_hide_processes(super_options));
        }
    }
    None
}

/// Whether a procfs superblock option list restricts which processes are
/// visible. Linux 5.8+ prints `hidepid` by name (`noaccess`, `invisible`,
/// `ptraceable`); older kernels print the numeric spelling.
#[cfg(target_os = "linux")]
fn proc_super_options_hide_processes(super_options: &str) -> bool {
    super_options.split(',').any(|option| {
        matches!(
            option.strip_prefix("hidepid="),
            Some("1" | "2" | "4" | "noaccess" | "invisible" | "ptraceable")
        )
    })
}

#[cfg(target_os = "linux")]
fn linux_process_group_state(stat: &[u8]) -> Option<(i32, char)> {
    let rest = &stat[stat.iter().rposition(|byte| *byte == b')')? + 1..];
    let mut fields = rest
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let state = *fields.next()?.first()? as char;
    fields.next()?;
    let process_group = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    Some((process_group, state))
}

#[cfg(target_os = "linux")]
fn linux_state_is_live_member(pgid: i32, process_group: i32, state: char) -> bool {
    process_group == pgid && state != 'Z' && state != 'X'
}

#[cfg(all(test, target_os = "linux"))]
mod linux_group_state_tests {
    #[test]
    fn named_hidepid_super_options_hide_processes() {
        // Linux 5.8+ renders hidepid by name in /proc/self/mountinfo.
        for hidden in [
            "rw,hidepid=invisible",
            "rw,hidepid=noaccess",
            "rw,hidepid=ptraceable,gid=10",
            "rw,hidepid=2",
            "rw,hidepid=1",
            "rw,hidepid=4",
        ] {
            assert!(super::proc_super_options_hide_processes(hidden), "{hidden}");
        }
        for visible in ["rw", "rw,hidepid=off", "rw,hidepid=0", "rw,subset=pid"] {
            assert!(
                !super::proc_super_options_hide_processes(visible),
                "{visible}"
            );
        }
    }

    #[test]
    fn process_group_state_parses_after_the_last_comm_parenthesis() {
        assert_eq!(
            super::linux_process_group_state(b"42 (worker ) name) Z 1 42 42 0"),
            Some((42, 'Z'))
        );
        assert_eq!(
            super::linux_process_group_state(b"43 (worker) S 1 42 42 0"),
            Some((42, 'S'))
        );
        assert_eq!(
            super::linux_process_group_state(b"44 (worker\xff) Z 1 42 42 0"),
            Some((42, 'Z'))
        );
        let leader = super::linux_process_group_state(b"42 (worker) Z 1 42 42 0");
        let worker = super::linux_process_group_state(b"45 (worker) S 1 42 42 0");
        assert_eq!(leader, Some((42, 'Z')));
        assert_eq!(worker, Some((42, 'S')));
        assert!(!super::linux_state_is_live_member(
            42,
            42,
            leader.unwrap().1
        ));
        assert!(super::linux_state_is_live_member(42, 42, worker.unwrap().1));
    }
}

/// Spawn `cmd` in its own process group (Job Object on Windows) and return the
/// child plus the group handle that reaps the whole tree.
pub fn spawn_grouped(cmd: &mut Command) -> std::io::Result<(std::process::Child, GroupHandle)> {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    let child = cmd.spawn()?;
    let pgid = child.id() as i32;
    Ok((child, GroupHandle { pgid }))
}

/// Arm `cmd` so the helper it spawns does not outlive thegn: on Linux the
/// child asks the kernel to SIGKILL it when its parent dies
/// (`PR_SET_PDEATHSIG`). A process group is not signalled when its parent
/// exits, so without this a renderer would be orphaned by a crash or a
/// shutdown that never reached the supervisor. The signal is keyed to the
/// forking *thread*, so the caller must spawn on a thread that stays alive
/// until the child is reaped (the preview worker runs `thegn_proc::run`
/// inline). Composes with `thegn_proc`'s own process-group setup. Elsewhere
/// this is a no-op.
#[cfg_attr(
    not(target_os = "linux"),
    allow(unused_variables, reason = "the parent-death signal is Linux-only")
)]
pub fn set_die_with_parent(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the pre_exec closure only calls async-signal-safe prctl and
        // getppid and allocates nothing.
        unsafe {
            let parent = libc::getpid();
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may have died before the prctl took effect.
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
}

/// Gate-only spelling keeps this call site explicit about its containment
/// requirement while reusing Unix's owned process-group setup.
pub fn spawn_gate_grouped(
    cmd: &mut Command,
) -> std::io::Result<(std::process::Child, GroupHandle)> {
    spawn_grouped(cmd)
}

/// Observe direct-child exit without reaping it. Keeping the child waitable
/// pins its pid while a gate may still need to terminate the owned process
/// group; the gate calls `Child::wait` only after group/output settlement.
pub fn gate_child_exited(child: &mut Child) -> io::Result<bool> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid initializes siginfo on success. WNOWAIT deliberately
    // leaves the child waitable, preventing pid reuse while its group is owned.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful waitid initialized the siginfo structure.
    Ok(unsafe { info.assume_init().si_pid() } != 0)
}

/// Spawn a native clipboard helper in its own process group.
pub fn spawn_clipboard_helper(
    cmd: &mut Command,
) -> std::io::Result<(std::process::Child, GroupHandle)> {
    spawn_grouped(cmd)
}

/// A desktop helper together with the process-group identity created for it.
/// The direct child stays owned here until group cleanup has completed and the
/// child has been waited, so callers cannot accidentally signal a reused PGID.
pub struct DesktopChild {
    child: Child,
    pgid: i32,
    state: DesktopChildState,
    #[cfg(test)]
    inject_group_cleanup_error_for_test: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DesktopChildState {
    Live,
    ObservedExited,
    Reaped,
    Uncertain,
}

impl DesktopChild {
    /// Spawn a notifier in a fresh process group.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;

        cmd.process_group(0);
        let child = cmd.spawn()?;
        let pgid = child.id() as i32;
        Ok(Self {
            child,
            pgid,
            state: DesktopChildState::Live,
            #[cfg(test)]
            inject_group_cleanup_error_for_test: false,
        })
    }

    /// Observe exit without consuming the wait status. A `true` result keeps
    /// the leader unreaped so its process group remains owned for cleanup.
    pub fn poll_exit(&mut self) -> io::Result<bool> {
        match self.state {
            DesktopChildState::ObservedExited => return Ok(true),
            DesktopChildState::Reaped => {
                return Err(io::Error::other("desktop child was already reaped"));
            }
            DesktopChildState::Uncertain => {
                return Err(io::Error::other(
                    "desktop child wait ownership is uncertain",
                ));
            }
            DesktopChildState::Live => {}
        }
        // SAFETY: zeroed siginfo is valid output storage; WNOHANG avoids a
        // blocking wait and WNOWAIT retains the direct-child identity.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result < 0 {
            self.state = DesktopChildState::Uncertain;
            return Err(io::Error::last_os_error());
        }
        let exited = unsafe { info.si_pid() } != 0;
        if exited {
            self.state = DesktopChildState::ObservedExited;
        }
        Ok(exited)
    }

    /// Terminate the owned group before reaping the direct child. This is also
    /// used after a normal exit: the unreaped leader keeps the original group
    /// identity available long enough to stop surviving descendants.
    #[expect(
        clippy::disallowed_methods,
        reason = "owned child wait runs only on the dedicated desktop dispatcher thread"
    )]
    pub fn terminate_and_wait(&mut self) -> io::Result<()> {
        let exited = match self.state {
            DesktopChildState::Live => self.poll_exit()?,
            DesktopChildState::ObservedExited => true,
            DesktopChildState::Reaped => {
                return Err(io::Error::other("desktop child was already reaped"));
            }
            DesktopChildState::Uncertain => {
                return Err(io::Error::other(
                    "desktop child wait ownership is uncertain",
                ));
            }
        };
        let group_error = {
            #[cfg(test)]
            if std::mem::replace(&mut self.inject_group_cleanup_error_for_test, false) {
                Some(io::Error::other("injected process-group cleanup error"))
            } else {
                nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(self.pgid),
                    nix::sys::signal::Signal::SIGKILL,
                )
                .err()
                .map(io::Error::from)
            }
            #[cfg(not(test))]
            {
                nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(self.pgid),
                    nix::sys::signal::Signal::SIGKILL,
                )
                .err()
                .map(io::Error::from)
            }
        };
        let child_error = if exited {
            None
        } else {
            self.child.kill().err()
        };
        let wait_result = self.child.wait();
        match wait_result {
            Ok(_) => self.state = DesktopChildState::Reaped,
            Err(error) => {
                self.state = DesktopChildState::Uncertain;
                return Err(error);
            }
        }
        // macOS and the BSDs report EPERM, not ESRCH, when the group holds only
        // zombies (the exited, still-unreaped leader keeps the group alive), so
        // after an observed exit EPERM means nothing was left to signal.
        if let Some(error) = group_error
            && error.raw_os_error() != Some(libc::ESRCH)
            && !(exited && error.raw_os_error() == Some(libc::EPERM))
        {
            return Err(error);
        }
        if let Some(error) = child_error
            && error.raw_os_error() != Some(libc::ESRCH)
        {
            return Err(error);
        }
        Ok(())
    }

    /// Whether the direct child's wait status has been consumed. After a
    /// [`Self::terminate_and_wait`] error this separates a cleanup-signal
    /// failure on an already-reaped child from uncertain wait ownership.
    pub fn is_reaped(&self) -> bool {
        self.state == DesktopChildState::Reaped
    }

    /// Reap only through the still-owned direct child. Used by quarantine;
    /// this method never signals a process group after ownership is uncertain.
    #[expect(
        clippy::disallowed_methods,
        reason = "owned child wait runs only on the dedicated desktop dispatcher thread"
    )]
    pub fn reap_owned(&mut self) -> io::Result<()> {
        if self.state == DesktopChildState::Reaped {
            return Err(io::Error::other("desktop child was already reaped"));
        }
        match self.child.wait() {
            Ok(_) => {
                self.state = DesktopChildState::Reaped;
                Ok(())
            }
            Err(error) => {
                self.state = DesktopChildState::Uncertain;
                Err(error)
            }
        }
    }

    /// Inject a group-cleanup failure before the real direct-child wait.
    #[cfg(test)]
    pub(crate) fn inject_group_cleanup_error_for_test(&mut self) {
        self.inject_group_cleanup_error_for_test = true;
    }

    #[cfg(test)]
    fn mark_wait_uncertain_for_test(&mut self) {
        self.state = DesktopChildState::Uncertain;
    }
}

#[cfg(test)]
mod desktop_child_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn group_signal_failure_after_reap_is_reported_as_reaped() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let mut child = DesktopChild::spawn(&mut command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !child.poll_exit().unwrap() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        child.inject_group_cleanup_error_for_test();
        assert!(child.terminate_and_wait().is_err());
        assert!(child.is_reaped());
    }

    #[test]
    fn observed_exit_keeps_group_owned_until_cleanup_and_reap() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let mut child = DesktopChild::spawn(&mut command).unwrap();
        for _ in 0..80 {
            if child.poll_exit().unwrap() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(child.poll_exit().unwrap());
        child.terminate_and_wait().unwrap();
        assert!(child.poll_exit().is_err());
        assert!(child.terminate_and_wait().is_err());
    }

    #[test]
    fn natural_leader_exit_cleans_held_descendant_before_reap() {
        let fixture = tempfile::tempdir().unwrap();
        let started_file = fixture.path().join("descendant.started");
        let survivor_file = fixture.path().join("descendant.survived");
        let script = format!(
            "(echo started > {}; sleep 2; echo survivor > {}) & exit 0",
            started_file.display(),
            survivor_file.display()
        );
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &script]);
        let mut child = DesktopChild::spawn(&mut command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !started_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(started_file.exists());
        while !child.poll_exit().unwrap() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(child.poll_exit().unwrap());
        child.terminate_and_wait().unwrap();
        std::thread::sleep(Duration::from_millis(2_200));
        assert!(
            !survivor_file.exists(),
            "held descendant survived process-group cleanup"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "reap the private fixture child after testing uncertain ownership"
    )]
    fn uncertain_wait_rejects_cleanup_without_signaling_cached_group() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 30"]);
        let mut child = DesktopChild::spawn(&mut command).unwrap();
        child.mark_wait_uncertain_for_test();
        assert!(child.terminate_and_wait().is_err());
        assert!(!child.is_reaped());
        child.child.kill().unwrap();
        child.child.wait().unwrap();
    }
}

/// Compositor shutdown: on SIGTERM/SIGHUP set `flag` and pulse `waker` so the
/// blocking `poll_input` returns and the loop exits gracefully at the top of
/// its next iteration. Must be called inside a tokio runtime. The returned task
/// ends with `true` once the signal arrived, `false` if it cannot be caught.
pub fn install_shutdown_signal(
    flag: Arc<AtomicBool>,
    waker: termwiz::terminal::TerminalWaker,
) -> tokio::task::JoinHandle<bool> {
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => return false,
        };
        let mut hup = match signal(SignalKind::hangup()) {
            Ok(s) => s,
            Err(_) => return false,
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = waker.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        true
    })
}

/// Register daemon termination signals synchronously, before the socket bind.
/// Tokio buffers signals received before the returned future is polled.
pub fn register_shutdown_signal() -> impl std::future::Future<Output = &'static str> + Send {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .expect("install SIGINT handler");
    async move {
        tokio::select! {
            _ = term.recv() => "sigterm",
            _ = interrupt.recv() => "sigint",
        }
    }
}

/// Forward a registered signal to the daemon's latched graceful-shutdown token.
pub fn spawn_shutdown_notifier(
    shutdown: tokio_util::sync::CancellationToken,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) {
    tokio::spawn(async move {
        signal.await;
        shutdown.cancel();
    });
}

/// `RLIM_INFINITY` as a `u64`. Darwin's value is `i64::MAX`, Linux's is
/// `u64::MAX`, so a hardcoded sentinel would print a 19-digit number as a real
/// limit on one of the two. `rlim_t` is `u64` on both, hence no cast.
pub fn rlim_infinity() -> u64 {
    libc::RLIM_INFINITY
}

/// `kern.maxfilesperproc` — the per-process fd ceiling the kernel enforces
/// regardless of an "unlimited" `RLIMIT_NOFILE`. `None` off macOS, or if the
/// sysctl is unavailable.
pub fn max_files_per_proc() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut out: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        let name = c"kern.maxfilesperproc";
        // SAFETY: `sysctlbyname` with a NUL-terminated name, a correctly sized
        // out-param and its matching length; no input buffer.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&raw mut out).cast(),
                &raw mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && out > 0).then_some(out as u64)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Create a symbolic link `link` → `target` (a file link; POSIX has one kind).
#[allow(dead_code)] // test support: the dispatch done-gate tests build a symlinked artifact
pub fn symlink_file(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Open a regular-file candidate without following a final symlink. Callers
/// still validate the opened descriptor's metadata before consuming it.
pub fn open_read_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        // Opening a FIFO for reading blocks until a writer appears, before the
        // caller's metadata check can reject it. `O_NONBLOCK` is inert for the
        // regular files callers accept (see `open_nofollow`).
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(test)]
mod private_open_tests {
    use std::os::unix::fs::FileTypeExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    #[expect(clippy::disallowed_methods, reason = "test fixture command")]
    fn open_read_nofollow_returns_promptly_for_a_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("report.fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut child = std::process::Command::new(executable)
            .args([
                "--exact",
                "platform::unix::private_open_tests::fifo_probe_child_opens_nonblocking",
                "--nocapture",
            ])
            .env("THEGN_FIFO_PROBE_PATH", &fifo)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "FIFO probe child failed: {status}");
                return;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                let status = child.wait().unwrap();
                panic!("FIFO probe child timed out and was reaped: {status}");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn fifo_probe_child_opens_nonblocking() {
        let Ok(path) = std::env::var("THEGN_FIFO_PROBE_PATH") else {
            return;
        };
        let file = super::open_read_nofollow(std::path::Path::new(&path)).unwrap();
        let metadata = file.metadata().unwrap();
        assert!(metadata.file_type().is_fifo());
        assert!(!metadata.is_file());
    }

    #[test]
    fn create_private_file_rejects_existing_inode_with_open_readers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.cast");
        std::fs::write(&path, b"old secret output").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut old_reader = std::fs::File::open(&path).unwrap();
        let error = super::create_private_file(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        let mut observed = Vec::new();
        std::io::Read::read_to_end(&mut old_reader, &mut observed).unwrap();
        assert_eq!(observed, b"old secret output");

        let new_path = dir.path().join("session-next.cast");
        let mut new_recording = super::create_private_file(&new_path).unwrap();
        std::io::Write::write_all(&mut new_recording, b"new terminal output").unwrap();
        let mut old_observed = Vec::new();
        std::io::Read::read_to_end(&mut old_reader, &mut old_observed).unwrap();
        assert!(
            old_observed.is_empty(),
            "the old descriptor cannot read the new inode"
        );
        drop(new_recording);

        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o644);
        assert_eq!(metadata.len(), b"old secret output".len() as u64);
        let new_metadata = std::fs::metadata(new_path).unwrap();
        assert_eq!(new_metadata.permissions().mode() & 0o777, 0o600);
    }
}

pub(crate) fn os_path_from_git_bytes(bytes: &[u8]) -> anyhow::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_vec(
        bytes.to_vec(),
    )))
}

pub(crate) fn display_git_path(path: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;

    match path.to_str() {
        Some(text) => text.to_owned(),
        None => path
            .as_os_str()
            .as_bytes()
            .iter()
            .flat_map(|byte| std::ascii::escape_default(*byte))
            .map(char::from)
            .collect(),
    }
}

#[cfg(test)]
mod git_path_tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    #[test]
    fn non_utf8_git_paths_preserve_bytes_and_escape_for_display() {
        let path = os_path_from_git_bytes(b"bad-\xff-name").expect("Unix paths are bytes");
        assert_eq!(path.as_os_str().as_bytes(), b"bad-\xff-name");
        assert_eq!(display_git_path(&path), "bad-\\xff-name");
    }
}

#[cfg(test)]
mod remote_credential_tests {
    #[test]
    #[expect(clippy::disallowed_methods)] // isolated /bin/sh data-safety fixture, test only
    fn credential_metacharacters_are_read_as_data_not_executed() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = "/host/worktree-a";
        let credential_path = temp
            .path()
            .join(crate::remote_enqueue_auth::credential_path(worktree));
        std::fs::create_dir_all(credential_path.parent().unwrap()).unwrap();
        let sentinel = temp.path().join("must-not-exist");
        let origin = format!("https://host.invalid/$(touch {})", sentinel.display());
        let token = format!("token; touch {}", sentinel.display());
        std::fs::write(&credential_path, format!("{origin}\n{token}\n")).unwrap();
        let script = format!(
            "{}printf '%s\\n%s\\n' \"$THEGN_CONTROL_URL\" \"$THEGN_CONTROL_TOKEN\"",
            crate::remote_enqueue_auth::source_prefix(worktree)
        );
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .envs(thegn_core::testenv::state_env_for(
                thegn_core::sandbox_backend::host_os(),
                temp.path(),
            ))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{origin}\n{token}\n")
        );
        assert!(!sentinel.exists());
    }
}
#[cfg(test)]
#[path = "perf_workloads_hydration.rs"]
mod perf_workloads_hydration;

#[cfg(all(test, target_os = "linux"))]
#[path = "sandbox_floor_preflight_tests.rs"]
mod sandbox_floor_preflight_tests;

#[cfg(test)]
#[path = "capability_identity_tests.rs"]
mod capability_identity_tests;

static INTERRUPT_SEEN: AtomicBool = AtomicBool::new(false);
static INTERRUPT_COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

extern "C" fn note_interrupt(_sig: libc::c_int) {
    INTERRUPT_SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
    INTERRUPT_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// While alive, SIGINT/SIGTERM are recorded instead of terminating the
/// process, so a CLI run that moved its child into a separate process group
/// (which the terminal's Ctrl-C no longer reaches) can forward the stop to
/// that group and exit cleanly. Previous dispositions are restored on drop.
pub struct InterruptGuard {
    prev: Vec<(nix::sys::signal::Signal, nix::sys::signal::SigAction)>,
}

impl InterruptGuard {
    pub fn install() -> Self {
        use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
        INTERRUPT_SEEN.store(false, std::sync::atomic::Ordering::SeqCst);
        INTERRUPT_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
        let action = SigAction::new(
            SigHandler::Handler(note_interrupt),
            SaFlags::empty(),
            SigSet::empty(),
        );
        let mut prev = Vec::new();
        for sig in [Signal::SIGINT, Signal::SIGTERM] {
            // SAFETY: the handler only stores to an atomic (async-signal-safe).
            if let Ok(old) = unsafe { sigaction(sig, &action) } {
                prev.push((sig, old));
            }
        }
        Self { prev }
    }

    /// Whether SIGINT/SIGTERM arrived since [`InterruptGuard::install`].
    pub fn fired(&self) -> bool {
        INTERRUPT_SEEN.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many SIGINT/SIGTERM arrived since [`InterruptGuard::install`].
    pub fn count(&self) -> u32 {
        INTERRUPT_COUNT.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The flag the handler sets, for supervisors that take a cancel
    /// `&AtomicBool` (`thegn_proc::run*`). It reads the same state as
    /// [`InterruptGuard::fired`].
    pub fn flag(&self) -> &'static AtomicBool {
        &INTERRUPT_SEEN
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        use nix::sys::signal::sigaction;
        for (sig, old) in self.prev.drain(..) {
            // SAFETY: restoring the disposition captured at install.
            let _ = unsafe { sigaction(sig, &old) }; // best-effort: restore on teardown
        }
    }
}

#[cfg(test)]
mod interrupt_guard_tests {
    use super::InterruptGuard;
    use std::sync::atomic::Ordering;

    // Never raises a real signal: the flag is stored directly.
    #[test]
    fn flag_reflects_fired() {
        let guard = InterruptGuard::install();
        assert!(!guard.fired());
        guard.flag().store(true, Ordering::SeqCst);
        assert!(guard.fired());
        guard.flag().store(false, Ordering::SeqCst);
        assert!(!guard.fired());
    }
}

#[cfg(test)]
mod autopilot_status_path_tests {
    use std::os::unix::ffi::OsStringExt;

    #[test]
    #[allow(clippy::disallowed_methods, reason = "test fixture git")]
    fn status_rejects_non_utf8_path_from_a_real_git_checkout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let checkout = temp
            .path()
            .join(std::ffi::OsString::from_vec(b"checkout-\xff".to_vec()));
        std::fs::create_dir(&checkout).expect("create checkout");
        let output = thegn_core::util::git_cmd(&checkout)
            .args(["init", "--quiet"])
            .output()
            .expect("run git init");
        assert!(output.status.success(), "git init failed: {output:?}");

        let error = crate::cmd::autopilot::status_from(
            &thegn_core::config::Config::default(),
            &checkout,
            true,
        )
        .expect_err("status must reject a native path it cannot key losslessly");
        assert!(
            error
                .to_string()
                .contains("unambiguous UTF-8 repository path")
        );
    }

    #[test]
    fn autopilot_repository_key_rejects_replacement_character_collisions() {
        let invalid = std::path::PathBuf::from(std::ffi::OsString::from_vec(
            b"/tmp/thegn-repo-\xff".to_vec(),
        ));
        let replacement = std::path::Path::new("/tmp/thegn-repo-\u{fffd}");
        let invalid_key = crate::autopilot_driver::autopilot_repo_key(&invalid);
        let replacement_key = crate::autopilot_driver::autopilot_repo_key(replacement);

        assert!(invalid_key.is_none());
        assert!(replacement_key.is_none());
    }
}

#[cfg(test)]
mod host_provision_umask_tests {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    const CHILD_ENV: &str = "THEGN_HOST_PROVISION_UMASK_CHILD";
    const TEST_NAME: &str = "platform::unix::host_provision_umask_tests::staging_modes_are_private_under_permissive_host_umask";

    #[test]
    fn staging_modes_are_private_under_permissive_host_umask() {
        if std::env::var_os(CHILD_ENV).is_some() {
            crate::host_provision::assert_private_staging_modes_under_test_umask();
            return;
        }

        let executable = std::env::current_exe().expect("test executable path");
        let mut command = Command::new(executable);
        command
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(CHILD_ENV, "1");
        // SAFETY: the pre-exec closure only invokes umask, which is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                // SAFETY: this changes only the child process's file-creation mask.
                libc::umask(0);
                Ok(())
            });
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "test re-runs itself as a bounded child"
        )]
        let output = command.output().expect("run permissive-umask child");
        assert!(
            output.status.success(),
            "status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(test)]
mod paste_image_process_tests {
    use crate::handlers::paste_image::drive_child;
    use std::time::{Duration, Instant};

    /// A descendant that inherits the output pipes must not hold the paste
    /// worker past the deadline. The old driver killed only the direct child,
    /// then joined its pipe readers, which waited for the grandchild's EOF.
    #[test]
    fn drive_child_deadline_is_not_held_by_a_pipe_holding_grandchild() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 20 & exec sleep 20"]);
        let started = Instant::now();

        let outcome = drive_child(cmd, &[], Duration::from_millis(300), 4096)
            .expect("timed-out child is reaped");
        let elapsed = started.elapsed();

        assert!(outcome.timed_out);
        assert!(!outcome.success);
        assert!(
            elapsed < Duration::from_secs(10),
            "a grandchild holding the pipes must not extend the deadline, elapsed: {elapsed:?}"
        );
    }

    /// The same holder after a successful exit: the path is reported promptly
    /// instead of after the grandchild finishes.
    #[test]
    fn drive_child_success_is_not_held_by_a_pipe_holding_grandchild() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "cat >/dev/null; sleep 20 & echo /remote/img.png"]);
        let started = Instant::now();

        let outcome =
            drive_child(cmd, b"png", Duration::from_secs(15), 4096).expect("child completes");
        let elapsed = started.elapsed();

        assert!(outcome.success, "stderr: {}", outcome.stderr);
        assert_eq!(
            String::from_utf8_lossy(&outcome.stdout).trim(),
            "/remote/img.png"
        );
        assert!(elapsed < Duration::from_secs(10), "elapsed: {elapsed:?}");
    }

    /// A remote that exits 0 without reading the image has not delivered it.
    #[test]
    fn drive_child_short_read_with_a_zero_exit_is_not_success() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "exec 0<&-; echo /remote/img.png"]);

        let payload = vec![7_u8; 300_000];
        let outcome = drive_child(cmd, &payload, Duration::from_secs(20), 4096)
            .expect("child status is returned");

        assert!(!outcome.success, "a truncated image must not be pasted");
        assert!(!outcome.stderr.trim().is_empty());
    }

    /// The local transport consumes all input but forwards only a prefix to
    /// the remote drop script. The receiver must reject its short file.
    #[test]
    fn drive_child_rejects_a_remote_file_shorter_than_the_payload() {
        let dir = tempfile::tempdir().expect("temporary remote drop dir");
        let payload = b"complete-payload";
        let name = "img-short-test.png";
        let script = thegn_core::paste_drop::remote_drop_script(
            &dir.path().to_string_lossy(),
            name,
            24,
            payload.len(),
        );
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(
                "tmp=$(mktemp); cat > \"$tmp\"; head -c 3 \"$tmp\" | sh -c \"$1\"; \
                 result=$?; rm -f \"$tmp\"; exit \"$result\"",
            )
            .arg("transport")
            .arg(script);

        let outcome = drive_child(cmd, payload, Duration::from_secs(20), 4096)
            .expect("transport process status is returned");

        assert!(
            !outcome.success,
            "a truncated remote file must not be pasted"
        );
        assert!(
            String::from_utf8_lossy(&outcome.stdout).trim().is_empty(),
            "no path on failure"
        );
        assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), &payload[..3]);
    }
}
