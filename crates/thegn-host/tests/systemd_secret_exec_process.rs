#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const SECRET_FD: i32 = 64;

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture waits for its helper child outside the host event loop"
)]
fn helper(
    payload: Option<&[u8]>,
    command: &str,
    terminal: bool,
    state_home: Option<&Path>,
) -> Output {
    let secret_fd = if payload.is_some() {
        SECRET_FD
    } else {
        i32::MAX
    };
    let source = payload.map(|bytes| {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let duplicate = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, SECRET_FD) };
        assert!(duplicate >= SECRET_FD);
        (file, duplicate)
    });
    let source_fd = source.as_ref().map(|(file, _)| file.as_raw_fd());
    let passed_fd = source.as_ref().map(|(_, duplicate)| *duplicate);

    let (mut master, mut slave) = if terminal {
        let mut master_fd = -1;
        let mut slave_fd = -1;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        for fd in [master_fd, slave_fd] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags >= 0);
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) },
                0
            );
        }
        // SAFETY: openpty returned two owned, open descriptors.
        (
            Some(unsafe { File::from_raw_fd(master_fd) }),
            Some(unsafe { File::from_raw_fd(slave_fd) }),
        )
    } else {
        (None, None)
    };
    let mut process = Command::new(env!("CARGO_BIN_EXE_thegn"));
    process
        .arg("__systemd-secret-exec")
        .arg(secret_fd.to_string())
        .arg("--")
        .arg("/bin/sh")
        .arg("-c")
        .arg(command);
    if let Some(state_home) = state_home {
        process
            .env("XDG_STATE_HOME", state_home)
            .env("THEGN_LOG", "1");
    }
    if let Some(slave) = slave.as_ref() {
        process
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
    } else {
        process
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    if let (Some(source_fd), Some(passed_fd)) = (source_fd, passed_fd) {
        unsafe {
            process.pre_exec(move || {
                if passed_fd != SECRET_FD && libc::dup2(passed_fd, SECRET_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let flags = libc::fcntl(SECRET_FD, libc::F_GETFD);
                if flags < 0 || libc::fcntl(SECRET_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if source_fd != SECRET_FD && libc::close(source_fd) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if passed_fd != SECRET_FD && passed_fd != source_fd && libc::close(passed_fd) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = process.spawn().unwrap();
    drop(process);
    drop(slave.take());
    if terminal {
        let status = child.wait().unwrap();
        let mut stdout = Vec::new();
        let mut buffer = [0; 1024];
        let mut master = master.take().unwrap();
        loop {
            match master.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => stdout.extend_from_slice(&buffer[..count]),
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("read payload PTY: {error}"),
            }
        }
        let output = Output {
            status,
            stdout,
            stderr: Vec::new(),
        };
        if let Some((_, passed_fd)) = source {
            assert_eq!(unsafe { libc::close(passed_fd) }, 0);
        }
        return output;
    }
    let output = child.wait_with_output().unwrap();
    if let Some((_, passed_fd)) = source {
        assert_eq!(unsafe { libc::close(passed_fd) }, 0);
    }
    output
}

#[test]
fn valid_secret_payload_reaches_exec_with_stdio_and_descriptor_closed() {
    let output = helper(
        Some(b"THEGN_LANE_SECRET=harmless-sentinel\n"),
        "test -t 0 && test -t 1 && test -t 2 && test ! -e /proc/self/fd/64 && printf '%s' \"$THEGN_LANE_SECRET\"",
        true,
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("harmless-sentinel"));
    assert!(output.stderr.is_empty());
}

#[test]
fn missing_secret_descriptor_refuses_before_payload_side_effect() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("thegn/logs")).unwrap();
    let marker = root.path().join("payload-ran");
    let output = helper(
        None,
        &format!("touch '{}'", marker.display()),
        false,
        Some(root.path()),
    );
    assert!(!output.status.success());
    assert!(!marker.exists());
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostics.contains("secret descriptor is unavailable"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("harmless-sentinel"));
}

#[test]
fn malformed_and_oversized_payloads_refuse_before_payload_side_effect() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("thegn/logs")).unwrap();
    let marker = root.path().join("payload-ran");
    let command = format!("touch '{}'", marker.display());

    let malformed = b"INVALID-NAME=harmless-sentinel\n";
    let mut oversized = b"THEGN_OVERSIZED=".to_vec();
    oversized.resize(65_536, b'x');
    oversized.push(b'\n');
    assert_eq!(oversized.len(), 65_537);

    for (payload, reason) in [
        (malformed.as_slice(), "malformed secret payload"),
        (
            oversized.as_slice(),
            "secret payload exceeds the byte limit",
        ),
    ] {
        let output = helper(Some(payload), &command, false, Some(root.path()));
        assert!(!output.status.success());
        assert!(!marker.exists());
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        assert!(diagnostics.contains(reason), "{diagnostics}");
        assert!(!diagnostics.contains("harmless-sentinel"));
    }
}

#[test]
fn too_many_valid_secret_variables_refuse_before_payload_side_effect() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("thegn/logs")).unwrap();
    let marker = root.path().join("payload-ran");
    let payload = (0..129)
        .map(|index| format!("THEGN_LANE_VAR_{index}=harmless-sentinel\n"))
        .collect::<String>();
    assert!(payload.len() < 65_536);

    let output = helper(
        Some(payload.as_bytes()),
        &format!("touch '{}'", marker.display()),
        false,
        Some(root.path()),
    );
    assert!(!output.status.success());
    assert!(!marker.exists());
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostics.contains("malformed secret payload"),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("harmless-sentinel"));
}
