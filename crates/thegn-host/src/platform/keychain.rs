//! macOS Keychain access through `/usr/bin/security`; other systems have no items.

/// The passwd name of the current uid.
pub(crate) fn account_name() -> Option<String> {
    #[cfg(unix)]
    {
        nix::unistd::User::from_uid(nix::unistd::getuid())
            .ok()
            .flatten()
            .map(|user| user.name)
    }
    #[cfg(not(unix))]
    {
        None
    }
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
