//! Private Linux entry point for consuming systemd-scoped secret descriptors.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Take};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

const MAX_SECRET_ENV_BYTES: usize = 64 * 1024;
const MAX_SECRET_ENV_VARS: usize = 128;

/// Validate and consume `FD -- COMMAND [ARG ...]`, then replace this process.
/// Errors deliberately contain no payload bytes or parsed environment values.
pub(super) fn run(args: impl Iterator<Item = OsString>) -> anyhow::Result<()> {
    let mut args = args;
    let fd = args
        .next()
        .and_then(|value| value.into_string().ok())
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|fd| *fd > 2)
        .ok_or_else(|| anyhow::anyhow!("invalid secret descriptor"))?;
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
        anyhow::bail!("missing command separator");
    }
    let program = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing payload command"))?;
    let command_args = args.collect::<Vec<_>>();

    let payload = read_payload(fd)?;
    let environment = parse_payload(&payload)?;

    let mut command = Command::new(program);
    command.args(command_args).envs(environment);
    let _exec_error = command.exec();
    anyhow::bail!("unable to exec payload command")
}

fn read_payload(fd: i32) -> anyhow::Result<Vec<u8>> {
    // SAFETY: `fcntl(F_GETFD)` establishes that `fd` is open before ownership
    // is transferred to File. This process is single-threaded in this entry path.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        anyhow::bail!("secret descriptor is unavailable");
    }
    // SAFETY: the descriptor was checked open above and is owned by this helper.
    let file = unsafe { File::from_raw_fd(fd) };
    let mut bounded: Take<File> = file.take((MAX_SECRET_ENV_BYTES + 1) as u64);
    let mut payload = Vec::with_capacity(MAX_SECRET_ENV_BYTES.min(4096));
    bounded
        .read_to_end(&mut payload)
        .map_err(|_| anyhow::anyhow!("unable to read secret descriptor"))?;
    if payload.len() > MAX_SECRET_ENV_BYTES {
        anyhow::bail!("secret payload exceeds the byte limit");
    }
    Ok(payload)
}

fn parse_payload(payload: &[u8]) -> anyhow::Result<Vec<(String, String)>> {
    if payload.is_empty() || payload.last() != Some(&b'\n') {
        anyhow::bail!("malformed secret payload");
    }

    let records = payload.split(|byte| *byte == b'\n').collect::<Vec<_>>();
    if records.len() < 2 || records.len() - 1 > MAX_SECRET_ENV_VARS {
        anyhow::bail!("malformed secret payload");
    }

    let mut seen = HashSet::with_capacity(records.len() - 1);
    let mut environment = Vec::with_capacity(records.len() - 1);
    for record in &records[..records.len() - 1] {
        let Some(separator) = record.iter().position(|byte| *byte == b'=') else {
            anyhow::bail!("malformed secret payload");
        };
        let key = &record[..separator];
        let value = &record[separator + 1..];
        let mut key_bytes = key.iter().copied();
        let valid_key = key_bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            && key_bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !valid_key || value.iter().any(|byte| *byte == b'\r' || *byte == 0) {
            anyhow::bail!("malformed secret payload");
        }
        let key =
            std::str::from_utf8(key).map_err(|_| anyhow::anyhow!("malformed secret payload"))?;
        let value =
            std::str::from_utf8(value).map_err(|_| anyhow::anyhow!("malformed secret payload"))?;
        if !seen.insert(key.to_owned()) {
            anyhow::bail!("malformed secret payload");
        }
        environment.push((key.to_owned(), value.to_owned()));
    }
    Ok(environment)
}
