//! The Keychain seal key source, run against an executable stand-in for
//! `/usr/bin/security`.
#[cfg(unix)]
mod unix {
    use super::super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for `/usr/bin/security` that records its argv and runs `body`.
    fn fake_security(dir: &std::path::Path, body: &str) -> KeychainSealKeySource {
        let program = dir.join("security");
        let argv = dir.join("argv");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n{body}\n",
                argv.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        KeychainSealKeySource {
            account: "build-host-1".to_string(),
            program,
            keychain: dir.join("login.keychain-db"),
            timeout: std::time::Duration::from_secs(5),
        }
    }

    #[test]
    fn keychain_source_reads_login_keychain_item_without_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let source = fake_security(dir.path(), "printf 'keychain-fixture-key\\n'");
        assert_eq!(source.read_key().unwrap(), b"keychain-fixture-key");
        let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
        let expected = format!(
            "find-generic-password\n-s\nthegn-seal\n-a\nbuild-host-1\n-w\n{}\n",
            dir.path().join("login.keychain-db").display()
        );
        assert_eq!(argv, expected);
    }

    #[test]
    fn keychain_source_unseals_what_its_key_sealed() {
        let dir = tempfile::tempdir().unwrap();
        let source = fake_security(dir.path(), "printf 'restart-stable-key\\n'");
        let sealed = seal(b"sentinel secret", &source.read_key().unwrap()).unwrap();
        assert_eq!(
            unseal(&sealed, &source.read_key().unwrap())
                .unwrap()
                .as_slice(),
            b"sentinel secret"
        );
    }

    #[test]
    fn keychain_source_distinguishes_missing_denied_and_empty_items() {
        let dir = tempfile::tempdir().unwrap();
        let missing = fake_security(dir.path(), "exit 44").read_key().unwrap_err();
        assert!(
            missing.to_string().contains("has no thegn-seal item"),
            "{missing}"
        );
        let denied = fake_security(dir.path(), "exit 36").read_key().unwrap_err();
        assert!(denied.to_string().contains("denied"), "{denied}");
        let empty = fake_security(dir.path(), "printf '\\n'")
            .read_key()
            .unwrap_err();
        assert!(empty.to_string().contains("no key material"), "{empty}");
    }

    #[test]
    fn keychain_source_abandons_a_hung_keychain_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = fake_security(dir.path(), "exec sleep 30");
        source.timeout = std::time::Duration::from_millis(200);
        let started = std::time::Instant::now();
        let error = source.read_key().unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }
}
