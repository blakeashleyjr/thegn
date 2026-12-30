//! Claude Code's macOS Keychain credential lookup for Lead harness homes. The
//! Keychain calls themselves are per-OS and live in `platform::keychain`.

use std::path::Path;

use sha2::{Digest as _, Sha256};
use unicode_normalization::UnicodeNormalization as _;

use crate::platform::keychain::{account_name, item_exists};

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
        .or_else(account_name)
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

    #[test]
    fn lead_logged_in_ignores_a_symlinked_credentials_file() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(&source, "credentials").unwrap();
        let link = home.join(".credentials.json");
        if let Err(error) = thegn_core::fsperm::create_symlink(&source, &link, false) {
            // Windows may refuse an unprivileged symlink.
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("fixture symlink: {error}");
        }
        assert!(!super::lead_logged_in(&home, false, &|_| panic!(
            "unexpected probe"
        )));
    }
}
