use super::*;
use std::os::fd::FromRawFd;

/// The master side of a test PTY, drained by a reader thread. termwiz's flush
/// ends in `tcdrain`, and on macOS `tcdrain` on a PTY slave waits until the
/// master has read the output (Linux returns at once), so an unread master
/// would hang every write. Dropping this stops the reader before closing the
/// only master descriptor, so the PTY really hangs up.
struct Master {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    _file: std::sync::Arc<std::fs::File>,
}

impl Drop for Master {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(reader) = self.reader.take() {
            reader.join().ok();
        }
    }
}

fn drained(master: std::fs::File) -> Master {
    let file = std::sync::Arc::new(master);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (reader_file, reader_stop) = (file.clone(), stop.clone());
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !reader_stop.load(std::sync::atomic::Ordering::Acquire) {
            let mut fds = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&*reader_file),
                events: libc::POLLIN,
                revents: 0,
            };
            // Bounded wait so a stop request is seen within 10 ms.
            // SAFETY: `fds` is one initialized pollfd that outlives the call.
            if unsafe { libc::poll(&mut fds, 1, 10) } > 0 {
                match std::io::Read::read(&mut &*reader_file, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
    });
    Master {
        stop,
        reader: Some(reader),
        _file: file,
    }
}

fn pty() -> (Master, std::fs::File) {
    let (mut master, mut slave) = (-1, -1);
    // Both descriptors belong solely to this test, never to /dev/tty.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    unsafe {
        (
            drained(std::fs::File::from_raw_fd(master)),
            std::fs::File::from_raw_fd(slave),
        )
    }
}

fn terminal(slave: &std::fs::File) -> UnixTerminal {
    let caps = Capabilities::new_with_hints(ProbeHints::default()).unwrap();
    let mut terminal = UnixTerminal::new_with(caps, slave, slave).unwrap();
    terminal.set_raw_mode().unwrap();
    terminal.enter_alternate_screen().unwrap();
    terminal.flush().unwrap();
    terminal
}

#[test]
fn split_sgr_mouse_report_survives_polling_through_100ms_gap() {
    use std::io::Write;
    use std::time::{Duration, Instant};

    let (master, slave) = pty();
    let mut terminal = terminal(&slave);
    let mut master_writer = &*master._file;
    master_writer.write_all(b"\x1b[<65;40;").unwrap();
    assert_eq!(
        terminal.poll_input(Some(Duration::from_millis(250))).unwrap(),
        None
    );

    let gap_started = Instant::now();
    while gap_started.elapsed() < Duration::from_millis(100) {
        assert_eq!(
            terminal.poll_input(Some(Duration::from_millis(10))).unwrap(),
            None
        );
    }
    master_writer.write_all(b"12M").unwrap();
    let event = terminal
        .poll_input(Some(Duration::from_millis(250)))
        .unwrap()
        .expect("completed SGR mouse report");
    assert!(matches!(&event, InputEvent::Mouse(_)), "{:?}", event);
    assert_eq!(
        terminal.poll_input(Some(Duration::from_millis(20))).unwrap(),
        None
    );
}

#[test]
fn healthy_drop_restores_saved_terminal_modes() {
    let (_master, slave) = pty();
    let saved = unsafe {
        let mut saved = std::mem::zeroed::<libc::termios>();
        assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut saved), 0);
        saved
    };
    drop(terminal(&slave));
    let restored = unsafe {
        let mut restored = std::mem::zeroed::<libc::termios>();
        assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut restored), 0);
        restored
    };
    // The kernel sets PENDIN itself (retype pending input) when a mode change races
    // buffered input; macOS leaves it set after the restore. It is not a mode we own.
    let own = !libc::PENDIN;
    assert_eq!(saved.c_lflag & own, restored.c_lflag & own);
    assert_eq!(saved.c_iflag, restored.c_iflag);
    assert_eq!(saved.c_oflag, restored.c_oflag);
    assert_eq!(saved.c_cflag, restored.c_cflag);
    assert_eq!(saved.c_cc, restored.c_cc);
}

#[test]
fn hung_up_pty_drop_is_non_panicking_after_explicit_cleanup() {
    let (master, slave) = pty();
    let mut terminal = terminal(&slave);
    drop(master);
    // Application teardown already attempts these operations. Buffered writes
    // can succeed here while the destructor's subsequent flush fails with EIO.
    terminal.exit_alternate_screen().ok();
    terminal.set_cooked_mode().ok();
    drop(terminal);
}

#[test]
fn hung_up_pty_drop_during_unwind_child() {
    if std::env::var_os("THEGN_TERMWIZ_UNWIND_CHILD").is_none() {
        return;
    }
    let primary = std::panic::catch_unwind(|| {
        let (master, slave) = pty();
        let _terminal = terminal(&slave);
        drop(master);
        panic!("primary test panic");
    });
    assert!(
        primary.is_err(),
        "the original panic must remain observable"
    );
}

#[test]
fn hung_up_pty_drop_during_unwind_does_not_abort() {
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only parent waits for its exact reexecuted PTY unwind fixture, off the compositor"
    )]
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(format!(
            "{}::hung_up_pty_drop_during_unwind_child",
            module_path!().split_once("::").unwrap().1
        ))
        .arg("--nocapture")
        .env("THEGN_TERMWIZ_UNWIND_CHILD", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "destruction aborted while unwinding: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

/// THE-2753c: a trackpad wheel burst from Ghostty queues more than one 64-byte
/// read of SGR reports in the tty. A full read is parsed with `maybe_more`
/// set, and a report cut at that boundary must still wait for its tail
/// instead of surfacing as Alt+`[` followed by `<65;40;12M` as typed text.
#[test]
fn wheel_burst_split_at_the_read_boundary_stays_mouse_input() {
    let (mut master_fd, mut slave_fd) = (-1, -1);
    // SAFETY: both descriptors belong solely to this test.
    let result = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: `dup` returns a fresh descriptor owned by `input`; the originals
    // are owned by the drained master and the slave file.
    let (mut input, _master, slave) = unsafe {
        let input = std::fs::File::from_raw_fd(libc::dup(master_fd));
        (
            input,
            drained(std::fs::File::from_raw_fd(master_fd)),
            std::fs::File::from_raw_fd(slave_fd),
        )
    };
    let mut terminal = terminal(&slave);

    // 20 wheel-down reports, 12 bytes each: 64 = 5 * 12 + 4, so the first
    // full read ends inside the sixth report (`ESC [ < 6`).
    let report = b"\x1b[<65;40;12M";
    let burst: Vec<u8> = report.iter().copied().cycle().take(report.len() * 20).collect();
    std::io::Write::write_all(&mut input, &burst).unwrap();

    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while events.len() < 20 && std::time::Instant::now() < deadline {
        if let Some(event) = terminal.poll_input(Some(std::time::Duration::from_millis(200))).unwrap() {
            events.push(event);
        }
    }
    let keys: Vec<_> = events
        .iter()
        .filter(|event| matches!(event, InputEvent::Key(_)))
        .collect();
    assert!(keys.is_empty(), "torn report leaked as keys: {:?}", keys);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, InputEvent::Mouse(_)))
            .count(),
        20,
        "{:?}",
        events
    );
}
