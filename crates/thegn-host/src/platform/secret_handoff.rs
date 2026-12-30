//! Secrets passed through an inherited descriptor instead of the environment.
//!
//! `nix/server-secret-handoff.sh` starts the server this way, and the server
//! starts its own provider bridges the same way. Only Unix launchers write a
//! handoff; elsewhere `adopt_env_handoff` does nothing.

use anyhow::Result;
#[cfg(unix)]
use anyhow::{Context as _, bail};

/// Names the inherited descriptor that carries the records.
#[cfg(unix)]
const ENV_HANDOFF_FD_VAR: &str = "THEGN_ENV_HANDOFF_FD";
/// Upper bound on the records, in bytes.
#[cfg(unix)]
const MAX_ENV_HANDOFF_BYTES: u64 = 1024 * 1024;

/// Take over the secrets a launcher passed through an inherited descriptor.
///
/// The values go to `thegn_core::secret_env`, not to the environment: children
/// inherit the environment, and each one would show the values in its own
/// `/proc/<pid>/environ`.
///
/// Must run before the first thread starts. Without the variable this is a
/// no-op. Errors never contain a record.
#[cfg(unix)]
pub(crate) fn adopt_env_handoff() -> Result<()> {
    let Some(value) = std::env::var_os(ENV_HANDOFF_FD_VAR) else {
        return Ok(());
    };
    // SAFETY: called from run_main before the first thread starts.
    unsafe { std::env::remove_var(ENV_HANDOFF_FD_VAR) };
    let fd = value
        .to_str()
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|fd| *fd > 2)
        .with_context(|| format!("{ENV_HANDOFF_FD_VAR} is not a usable descriptor number"))?;
    let payload = read_env_handoff(fd)?;
    thegn_core::secret_env::adopt(
        parse_env_handoff(&payload)?
            .into_iter()
            .map(|(name, value)| (name.to_os_string(), value.to_os_string())),
    );
    #[cfg(target_os = "linux")]
    thegn_core::secret_env::install_bridge_handoff(attach_to_child);
    Ok(())
}

/// No launcher writes a handoff on this platform.
#[cfg(not(unix))]
pub(crate) fn adopt_env_handoff() -> Result<()> {
    Ok(())
}

/// Read the handoff to its end and close the descriptor.
#[cfg(unix)]
fn read_env_handoff(fd: i32) -> Result<Vec<u8>> {
    use std::io::Read as _;
    use std::os::fd::FromRawFd as _;
    // SAFETY: F_GETFD only checks that the descriptor is open.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        bail!("the secret handoff descriptor is not open");
    }
    // SAFETY: the launcher opened this descriptor for this process alone, and
    // nothing else here refers to it.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut payload = Vec::new();
    file.take(MAX_ENV_HANDOFF_BYTES + 1)
        .read_to_end(&mut payload)
        .context("the secret handoff could not be read")?;
    if payload.len() as u64 > MAX_ENV_HANDOFF_BYTES {
        bail!("the secret handoff exceeds {MAX_ENV_HANDOFF_BYTES} bytes");
    }
    Ok(payload)
}

/// Split NUL-terminated `NAME=VALUE` records, keeping values byte for byte.
#[cfg(unix)]
fn parse_env_handoff(payload: &[u8]) -> Result<Vec<(&std::ffi::OsStr, &std::ffi::OsStr)>> {
    use std::os::unix::ffi::OsStrExt as _;
    let records = payload
        .strip_suffix(b"\0")
        .context("the secret handoff is empty or truncated")?;
    records
        .split(|byte| *byte == 0)
        .map(|record| {
            let separator = record
                .iter()
                .position(|byte| *byte == b'=')
                .filter(|separator| *separator > 0)
                .context("the secret handoff holds a malformed record")?;
            Ok((
                std::ffi::OsStr::from_bytes(&record[..separator]),
                std::ffi::OsStr::from_bytes(&record[separator + 1..]),
            ))
        })
        .collect()
}

/// Make `command` inherit `records` on an anonymous in-memory file. Only this
/// child gets the descriptor: it stays close-on-exec for every other one.
#[cfg(target_os = "linux")]
fn attach_to_child(command: &mut std::process::Command, records: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::process::CommandExt as _;
    // SAFETY: the name is a NUL-terminated literal and the flag is valid.
    let fd = unsafe { libc::memfd_create(c"thegn-secret-handoff".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: memfd_create just returned this descriptor and nothing else owns it.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(records)?;
    command.env(ENV_HANDOFF_FD_VAR, file.as_raw_fd().to_string());
    let prepare = move || {
        let fd = file.as_raw_fd();
        // SAFETY: lseek is async-signal-safe and the closure owns the descriptor.
        let rewound = unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } == 0;
        // SAFETY: as above, for fcntl.
        let inherited = unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } == 0;
        if rewound && inherited {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    // SAFETY: the closure makes only async-signal-safe calls and does not allocate.
    unsafe { command.pre_exec(prepare) };
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn env_handoff_records_keep_values_intact_and_refuse_damage() {
        let records = parse_env_handoff(b"A_KEY=x=y\nz\0B_TOKEN=\0").unwrap();
        assert_eq!(
            records,
            [
                ("A_KEY".as_ref(), "x=y\nz".as_ref()),
                ("B_TOKEN".as_ref(), "".as_ref()),
            ] as [(&std::ffi::OsStr, &std::ffi::OsStr); 2]
        );
        for damaged in [&b""[..], b"A_KEY=cut", b"=sentinel\0", b"sentinel\0"] {
            let error = parse_env_handoff(damaged).unwrap_err().to_string();
            assert!(!error.contains("sentinel"), "{error}");
        }
    }

    /// The child reads the records from its descriptor, and its environment
    /// names only the descriptor.
    #[cfg(target_os = "linux")]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test waits for its short-lived helper outside the event loop"
    )]
    fn a_child_reads_the_records_from_its_descriptor_only() {
        let mut command = std::process::Command::new("/bin/sh");
        command.arg("-c").arg(
            "tr '\\0' '\\n' <\"/proc/self/fd/$THEGN_ENV_HANDOFF_FD\"; echo --; \
             tr '\\0' '\\n' <\"/proc/$$/environ\"",
        );
        attach_to_child(&mut command, b"A_TOKEN=child-sentinel\0").unwrap();
        // The records can be read again by a second start of the same command.
        for _ in 0..2 {
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let (records, environ) = stdout.split_once("--\n").unwrap();
            assert_eq!(records, "A_TOKEN=child-sentinel\n");
            assert!(environ.contains("THEGN_ENV_HANDOFF_FD="));
            assert!(!environ.contains("child-sentinel"));
        }
    }
}
