//! Claude Code's macOS Keychain credential lookup for Lead harness homes.

use std::path::Path;

use sha2::{Digest as _, Sha256};
use unicode_normalization::UnicodeNormalization as _;

/// Claude Code's macOS Keychain service for a `CLAUDE_CONFIG_DIR` value.
pub(crate) fn claude_service(config_dir: &str) -> String {
    let normalized: String = config_dir.nfc().collect();
    let digest = Sha256::digest(normalized.as_bytes());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut suffix = String::with_capacity(8);
    for byte in &digest[..4] {
        suffix.push(char::from(HEX[(byte >> 4) as usize]));
        suffix.push(char::from(HEX[(byte & 0x0f) as usize]));
    }
    format!("Claude Code-credentials-{suffix}")
}

/// The Keychain account Claude Code uses: `$USER`, then the passwd name.
pub(crate) fn claude_account() -> Option<String> {
    std::env::var("USER")
        .ok()
        .filter(|user| !user.is_empty())
        .or_else(passwd_name)
}

#[cfg(unix)]
fn passwd_name() -> Option<String> {
    let mut buffer_len = 16 * 1024;
    loop {
        let mut record = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut result = std::ptr::null_mut();
        let mut buffer = vec![0_u8; buffer_len];
        // SAFETY: the record and buffer are writable for the duration of the call.
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                record.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && buffer_len < 1024 * 1024 {
            buffer_len *= 2;
            continue;
        }
        if status != 0 || result.is_null() {
            return None;
        }
        // SAFETY: successful getpwuid_r initialized the record and pw_name points into buffer.
        let record = unsafe { record.assume_init() };
        if record.pw_name.is_null() {
            return None;
        }
        // SAFETY: pw_name is a NUL-terminated string owned by the live buffer.
        let name = unsafe { std::ffi::CStr::from_ptr(record.pw_name) };
        return name.to_str().ok().map(str::to_owned);
    }
}

#[cfg(not(unix))]
fn passwd_name() -> Option<String> {
    None
}

/// Check whether a Keychain item exists without asking Keychain to reveal its secret.
pub(crate) fn item_exists(_service: &str, _account: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        static NEVER: AtomicBool = AtomicBool::new(false);
        let mut command = Command::new("/usr/bin/security");
        command.args(["find-generic-password", "-s", _service, "-a", _account]);
        let result =
            crate::agent_run::bounded::run_bounded(&mut command, Duration::from_secs(5), &NEVER);
        matches!(
            result.outcome,
            crate::agent_run::bounded::AgentRunOutcome::Exited(status) if status.success()
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Read the secret (`-w`); `Ok(None)` means the item is absent.
#[allow(dead_code)]
pub(crate) fn read_secret(_service: &str, _account: &str) -> anyhow::Result<Option<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        static NEVER: AtomicBool = AtomicBool::new(false);
        let mut command = Command::new("/usr/bin/security");
        command.args([
            "find-generic-password",
            "-s",
            _service,
            "-a",
            _account,
            "-w",
        ]);
        let result =
            crate::agent_run::bounded::run_bounded(&mut command, Duration::from_secs(5), &NEVER);
        match result.outcome {
            crate::agent_run::bounded::AgentRunOutcome::Exited(status) if status.success() => {
                let stdout = result.stdout;
                if stdout.truncated {
                    return Err(anyhow::anyhow!(
                        "reading the login's Keychain item failed: output truncated"
                    ));
                }
                let mut bytes = stdout.bytes;
                if bytes.last() == Some(&b'\n') {
                    bytes.pop();
                }
                Ok(Some(bytes))
            }
            crate::agent_run::bounded::AgentRunOutcome::Exited(status)
                if status.code() == Some(44) =>
            {
                Ok(None)
            }
            crate::agent_run::bounded::AgentRunOutcome::Exited(status) => Err(anyhow::anyhow!(
                "reading the login's Keychain item failed: exit {}",
                status
                    .code()
                    .map_or_else(|| "signal".to_string(), |code| code.to_string())
            )),
            crate::agent_run::bounded::AgentRunOutcome::Spawn(_) => Err(anyhow::anyhow!(
                "reading the login's Keychain item failed: spawn failed"
            )),
            crate::agent_run::bounded::AgentRunOutcome::Reap(_) => Err(anyhow::anyhow!(
                "reading the login's Keychain item failed: reap failed"
            )),
            crate::agent_run::bounded::AgentRunOutcome::TimedOut => Err(anyhow::anyhow!(
                "reading the login's Keychain item failed: timed out"
            )),
            crate::agent_run::bounded::AgentRunOutcome::Cancelled => Err(anyhow::anyhow!(
                "reading the login's Keychain item failed: cancelled"
            )),
            crate::agent_run::bounded::AgentRunOutcome::Unsettled => Err(anyhow::anyhow!(
                "reading the login's Keychain item failed: unsettled process group"
            )),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(None)
    }
}

/// Best-effort delete of a Claude Code Keychain item.
#[allow(dead_code)]
pub(crate) fn delete_item(_service: &str, _account: &str) {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        static NEVER: AtomicBool = AtomicBool::new(false);
        let mut command = Command::new("/usr/bin/security");
        command.args(["delete-generic-password", "-s", _service, "-a", _account]);
        let result =
            crate::agent_run::bounded::run_bounded(&mut command, Duration::from_secs(5), &NEVER);
        if !matches!(
            result.outcome,
            crate::agent_run::bounded::AgentRunOutcome::Exited(status) if status.success()
        ) {
            tracing::warn!(target: "thegn::lead", "could not delete a Claude Code Keychain item");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {}
}

/// Whether a Lead harness home has credentials in its file or macOS Keychain.
pub(crate) fn lead_logged_in(home: &Path, macos: bool, probe: &dyn Fn(&str) -> bool) -> bool {
    let credentials = home.join(".credentials.json");
    if std::fs::symlink_metadata(credentials).is_ok_and(|metadata| metadata.is_file()) {
        return true;
    }
    macos && probe(&claude_service(&home.to_string_lossy()))
}

/// Check the canonical harness home used as Claude Code's `CLAUDE_CONFIG_DIR`.
#[allow(dead_code)]
pub(crate) fn lead_logged_in_now(state_home: &Path, harness: &str) -> bool {
    let home = state_home
        .join("thegn")
        .join(thegn_core::lead_sandbox::HARNESS_HOME_DIR)
        .join(harness);
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    lead_logged_in(&home, cfg!(target_os = "macos"), &|service| {
        claude_account().is_some_and(|account| item_exists(service, &account))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn claude_service_hashes_the_config_dir() {
        let service = super::claude_service("/tmp/x");
        assert_eq!(service, "Claude Code-credentials-2e56aa36");
        assert!(service.starts_with("Claude Code-credentials-"));
        assert_eq!(service.len(), "Claude Code-credentials-".len() + 8);
        assert_ne!(service, super::claude_service("/tmp/y"));
    }

    #[test]
    fn lead_logged_in_accepts_the_file_without_probing() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".credentials.json"), "credentials").unwrap();
        assert!(super::lead_logged_in(root.path(), true, &|_| panic!(
            "unexpected probe"
        )));
    }

    #[test]
    fn lead_logged_in_uses_the_keychain_probe_on_macos_only() {
        let root = tempfile::tempdir().unwrap();
        let expected = super::claude_service(&root.path().to_string_lossy());
        assert!(super::lead_logged_in(root.path(), true, &|service| service == expected));
        assert!(!super::lead_logged_in(root.path(), true, &|_| false));
        assert!(!super::lead_logged_in(root.path(), false, &|_| panic!(
            "unexpected probe"
        )));
    }

    #[cfg(unix)]
    #[test]
    fn lead_logged_in_ignores_a_symlinked_credentials_file() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(&source, "credentials").unwrap();
        std::os::unix::fs::symlink(source, home.join(".credentials.json")).unwrap();
        assert!(!super::lead_logged_in(&home, false, &|_| panic!(
            "unexpected probe"
        )));
    }
}
