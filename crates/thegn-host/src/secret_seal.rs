//! Authenticated envelopes for managed secrets.
//!
//! The key source is deliberately a host-side seam: core describes the
//! configuration vocabulary, while environment and private-file access stay
//! here with the rest of the secret-store substrate.

use anyhow::{Context, Result, bail};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 15] = b"\0THEGN-SEAL-V1\0";
pub(crate) const MARKER_LEN: usize = MAGIC.len();
const NONCE_LEN: usize = 12;
const WRAPPED_KEY_LEN: usize = 32 + 16;
const HEADER_LEN: usize = MAGIC.len() + NONCE_LEN + NONCE_LEN + WRAPPED_KEY_LEN;

static SEAL_KEY: std::sync::OnceLock<Option<std::result::Result<Vec<u8>, String>>> =
    std::sync::OnceLock::new();

/// A pluggable source for the key-encryption key.
pub(crate) trait SealKeySource: Send + Sync {
    /// Read the key material without exposing it in diagnostics.
    fn read_key(&self) -> Result<Vec<u8>>;
}

/// Read seal key material from an environment variable.
pub(crate) struct EnvSealKeySource(pub(crate) String);

impl SealKeySource for EnvSealKeySource {
    fn read_key(&self) -> Result<Vec<u8>> {
        let key = std::env::var_os(&self.0)
            .with_context(|| format!("seal key environment variable {} is unavailable", self.0))?;
        // SAFETY: install() runs in run_main before the first thread (the credential-audit writer
        // is started after profile reroot; see install_credential_audit_sink in main.rs).
        unsafe { std::env::remove_var(&self.0) };
        let key = key.into_string().map_err(|_| {
            anyhow::anyhow!("seal key environment variable {} is not UTF-8", self.0)
        })?;
        if key.trim().is_empty() {
            bail!("seal key environment variable {} is empty", self.0);
        }
        Ok(key.into_bytes())
    }
}

/// Read seal key material from an exact-0600 file.
pub(crate) struct FileSealKeySource(pub(crate) std::path::PathBuf);

impl SealKeySource for FileSealKeySource {
    fn read_key(&self) -> Result<Vec<u8>> {
        let key = thegn_core::fsperm::read_worker_secret_file(&self.0, 64 * 1024)
            .map_err(|error| anyhow::anyhow!("seal key file is unavailable or denied: {error:?}"))?;
        if key.trim().is_empty() {
            bail!("seal key file contains no key material");
        }
        Ok(key.into_bytes())
    }
}

/// The Keychain service every `keychain:ACCOUNT` seal key lives under.
pub(crate) const KEYCHAIN_SEAL_SERVICE: &str = "thegn-seal";
/// How long the startup read may wait on the Keychain before it is abandoned.
const KEYCHAIN_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Upper bound on the key bytes accepted from the Keychain tool.
const KEYCHAIN_MAX_KEY_BYTES: u64 = 64 * 1024;
/// `security` exit status for errSecItemNotFound (-25300).
const SECURITY_EXIT_ITEM_NOT_FOUND: i32 = 44;
/// `security` exit status for errSecInteractionNotAllowed (-25308).
const SECURITY_EXIT_INTERACTION_NOT_ALLOWED: i32 = 36;
/// `security` exit status for errSecAuthFailed (-25293).
const SECURITY_EXIT_AUTH_FAILED: i32 = 51;

/// Read seal key material from the macOS login Keychain.
///
/// The read goes through `/usr/bin/security` rather than the Keychain API so
/// the item's access list names the Apple-signed tool, not the `thegn` binary:
/// an upgraded binary at a new path then keeps headless access without a
/// Keychain prompt. Running a child process also starts no thread in the host,
/// which keeps the single-threaded startup contract of `install`.
pub(crate) struct KeychainSealKeySource {
    pub(crate) account: String,
    pub(crate) program: std::path::PathBuf,
    pub(crate) keychain: std::path::PathBuf,
    pub(crate) timeout: std::time::Duration,
}

impl KeychainSealKeySource {
    /// The login-Keychain source for `account` in the current user's home.
    pub(crate) fn login(account: &str) -> Self {
        let home = crate::platform::account_home().unwrap_or_else(thegn_core::util::home);
        Self {
            account: account.to_string(),
            program: "/usr/bin/security".into(),
            keychain: home.join("Library/Keychains/login.keychain-db"),
            timeout: KEYCHAIN_READ_TIMEOUT,
        }
    }
}

impl SealKeySource for KeychainSealKeySource {
    fn read_key(&self) -> Result<Vec<u8>> {
        use std::io::Read;
        let mut child = std::process::Command::new(&self.program)
            .arg("find-generic-password")
            .arg("-s")
            .arg(KEYCHAIN_SEAL_SERVICE)
            .arg("-a")
            .arg(&self.account)
            .arg("-w")
            .arg(&self.keychain)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| {
                anyhow::anyhow!(
                    "login Keychain is unavailable: could not run {} ({error}); keychain key sources need macOS",
                    self.program.display()
                )
            })?;
        let deadline = std::time::Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Ok(None) => {
                    if let Err(error) = child.kill() {
                        tracing::debug!(target: "thegn::secret", %error, "keychain read kill failed");
                    }
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "startup-only reap of a child that was just killed, before the event loop exists"
                    )]
                    let reaped = child.wait();
                    if let Err(error) = reaped {
                        tracing::debug!(target: "thegn::secret", %error, "keychain read reap failed");
                    }
                    bail!(
                        "login Keychain read timed out after {}s; unlock the login Keychain and restart",
                        self.timeout.as_secs()
                    );
                }
                Err(error) => bail!("login Keychain read failed: {error}"),
            }
        };
        match status.code() {
            Some(0) => {}
            Some(SECURITY_EXIT_ITEM_NOT_FOUND) => bail!(
                "login Keychain has no {KEYCHAIN_SEAL_SERVICE} item for account {}",
                self.account
            ),
            Some(SECURITY_EXIT_INTERACTION_NOT_ALLOWED | SECURITY_EXIT_AUTH_FAILED) => bail!(
                "login Keychain denied the {KEYCHAIN_SEAL_SERVICE} item for account {}; unlock the login Keychain or allow /usr/bin/security on the item",
                self.account
            ),
            Some(code) => bail!("login Keychain read failed with status {code}"),
            None => bail!("login Keychain read was terminated by a signal"),
        }
        let mut key = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout
                .take(KEYCHAIN_MAX_KEY_BYTES + 1)
                .read_to_end(&mut key)
                .context("login Keychain key could not be read")?;
        }
        if key.len() as u64 > KEYCHAIN_MAX_KEY_BYTES {
            bail!("login Keychain key exceeds {KEYCHAIN_MAX_KEY_BYTES} bytes");
        }
        // `security -w` terminates the password with one newline.
        if key.ends_with(b"\n") {
            key.pop();
            if key.ends_with(b"\r") {
                key.pop();
            }
        }
        if key.iter().all(u8::is_ascii_whitespace) {
            bail!("login Keychain item contains no key material");
        }
        Ok(key)
    }
}

/// Build the configured source, or explain the accepted forms.
fn configured_source(value: &str) -> std::result::Result<Box<dyn SealKeySource>, String> {
    let (scheme, operand) = value.split_once(':').unwrap_or(("", ""));
    let operand = operand.trim();
    match scheme {
        "env" if !operand.is_empty() => Ok(Box::new(EnvSealKeySource(operand.to_string()))),
        "file" if !operand.is_empty() => {
            let path = thegn_core::util::expand_tilde(operand);
            Ok(Box::new(FileSealKeySource(path.into())))
        }
        "keychain" if !operand.is_empty() => Ok(Box::new(KeychainSealKeySource::login(operand))),
        _ => Err("key_source must be env:NAME, file:PATH or keychain:ACCOUNT".to_string()),
    }
}

/// Install the configured source once, before host threads can start.
pub(crate) fn install(configured: Option<&str>) {
    let material = configured.map(|value| {
        let source = configured_source(value)?;
        source.read_key().map_err(|error| error.to_string())
    });
    match SEAL_KEY.set(material) {
        Ok(()) | Err(_) => {}
    }
}

pub(crate) fn key_material() -> std::result::Result<&'static [u8], &'static str> {
    match SEAL_KEY.get() {
        Some(Some(Ok(key))) => Ok(key),
        Some(Some(Err(error))) => Err(error),
        Some(None) | None => Err("no seal key source configured"),
    }
}

pub(crate) fn enabled() -> bool {
    matches!(SEAL_KEY.get(), Some(Some(_)))
}

/// Whether startup has run `install` (with or without a configured source).
pub(crate) fn installed() -> bool {
    SEAL_KEY.get().is_some()
}

pub(crate) fn is_sealed_entry(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// Encrypt a value with a fresh data key, then wrap that data key with the KEK.
pub(crate) fn seal(plaintext: &[u8], kek_material: &[u8]) -> Result<Vec<u8>> {
    let kek = derive_key(kek_material)?;
    let rng = SystemRandom::new();
    let mut data_key = [0_u8; 32];
    let mut wrap_nonce = [0_u8; NONCE_LEN];
    let mut data_nonce = [0_u8; NONCE_LEN];
    rng.fill(&mut data_key)
        .map_err(|_| anyhow::anyhow!("seal data key generation failed"))?;
    rng.fill(&mut wrap_nonce)
        .map_err(|_| anyhow::anyhow!("seal nonce generation failed"))?;
    rng.fill(&mut data_nonce)
        .map_err(|_| anyhow::anyhow!("seal nonce generation failed"))?;

    let mut wrapped_key = data_key.to_vec();
    key(&kek)?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(wrap_nonce),
            Aad::from(b"thegn managed data key v1"),
            &mut wrapped_key,
        )
        .map_err(|_| anyhow::anyhow!("seal data key failed"))?;

    let mut ciphertext = plaintext.to_vec();
    key(&data_key)?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(data_nonce),
            Aad::from(b"thegn managed secret v1"),
            &mut ciphertext,
        )
        .map_err(|_| anyhow::anyhow!("seal secret failed"))?;

    let mut envelope = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    envelope.extend_from_slice(MAGIC);
    envelope.extend_from_slice(&wrap_nonce);
    envelope.extend_from_slice(&data_nonce);
    envelope.extend_from_slice(&wrapped_key);
    envelope.extend_from_slice(&ciphertext);
    Ok(envelope)
}

/// Open an authenticated managed-secret envelope.
pub(crate) fn unseal(envelope: &[u8], kek_material: &[u8]) -> Result<Vec<u8>> {
    if envelope.len() < HEADER_LEN + 16 || !envelope.starts_with(MAGIC) {
        bail!("managed secret envelope is malformed");
    }
    let kek = derive_key(kek_material)?;
    let wrap_nonce_start = MAGIC.len();
    let data_nonce_start = wrap_nonce_start + NONCE_LEN;
    let wrapped_key_start = data_nonce_start + NONCE_LEN;
    let ciphertext_start = wrapped_key_start + WRAPPED_KEY_LEN;
    let wrap_nonce: [u8; NONCE_LEN] = envelope[wrap_nonce_start..data_nonce_start]
        .try_into()
        .context("managed secret envelope has an invalid wrap nonce")?;
    let data_nonce: [u8; NONCE_LEN] = envelope[data_nonce_start..wrapped_key_start]
        .try_into()
        .context("managed secret envelope has an invalid data nonce")?;
    let mut wrapped_key = envelope[wrapped_key_start..ciphertext_start].to_vec();
    let data_key = key(&kek)?
        .open_in_place(
            Nonce::assume_unique_for_key(wrap_nonce),
            Aad::from(b"thegn managed data key v1"),
            &mut wrapped_key,
        )
        .map_err(|_| anyhow::anyhow!("seal key denied: managed secret authentication failed"))?;
    let data_key: [u8; 32] = data_key
        .try_into()
        .map_err(|_| anyhow::anyhow!("managed secret data key has an invalid length"))?;
    let mut ciphertext = envelope[ciphertext_start..].to_vec();
    let plaintext = key(&data_key)?
        .open_in_place(
            Nonce::assume_unique_for_key(data_nonce),
            Aad::from(b"thegn managed secret v1"),
            &mut ciphertext,
        )
        .map_err(|_| anyhow::anyhow!("seal key denied: managed secret authentication failed"))?;
    Ok(plaintext.to_vec())
}

fn derive_key(material: &[u8]) -> Result<[u8; 32]> {
    if material.is_empty() {
        bail!("seal key source returned no key material");
    }
    Ok(Sha256::digest(material).into())
}

fn key(bytes: &[u8; 32]) -> Result<LessSafeKey> {
    UnboundKey::new(&AES_256_GCM, bytes)
        .map(LessSafeKey::new)
        .map_err(|_| anyhow::anyhow!("could not initialize authenticated encryption"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for `/usr/bin/security` that records its argv and runs `body`.
    #[cfg(unix)]
    fn fake_security(dir: &std::path::Path, body: &str) -> KeychainSealKeySource {
        use std::os::unix::fs::PermissionsExt;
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[test]
    fn keychain_source_without_the_security_tool_is_unavailable() {
        let source = KeychainSealKeySource {
            account: "build-host-1".to_string(),
            program: "/nonexistent/thegn-test/security".into(),
            keychain: "/nonexistent/login.keychain-db".into(),
            timeout: std::time::Duration::from_secs(1),
        };
        let error = source.read_key().unwrap_err().to_string();
        assert!(
            error.contains("unavailable") && error.contains("macOS"),
            "{error}"
        );
    }

    #[test]
    fn key_source_scheme_accepts_keychain_and_rejects_unknown_forms() {
        assert!(configured_source("keychain:build-host-1").is_ok());
        assert!(configured_source("env:THEGN_SEAL_KEY").is_ok());
        for invalid in ["keychain:", "keychain:  ", "vault:x", "nothing"] {
            let error = configured_source(invalid).err().unwrap();
            assert!(error.contains("keychain:ACCOUNT"), "{invalid}: {error}");
        }
    }

    #[test]
    fn managed_secret_envelope_round_trips() {
        let sealed = seal(b"sentinel secret", b"first-key-material").unwrap();
        assert!(is_sealed_entry(&sealed));
        assert!(
            !sealed
                .windows(b"sentinel secret".len())
                .any(|w| w == b"sentinel secret")
        );
        assert_eq!(
            unseal(&sealed, b"first-key-material").unwrap().as_slice(),
            b"sentinel secret"
        );
    }

    #[test]
    fn versioned_marker_does_not_misclassify_legacy_plaintext_prefixes() {
        assert!(!is_sealed_entry(b"TGSEAL01 was a plaintext token"));
        assert!(is_sealed_entry(b"\0THEGN-SEAL-V1\0corrupt"));
    }

    #[test]
    fn managed_secret_file_contains_no_plaintext_sentinel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("managed.token");
        let sealed = seal(b"filesystem sentinel value", b"first-key-material").unwrap();
        std::fs::write(&path, sealed).unwrap();
        let bytes = std::fs::read(path).unwrap();
        assert!(
            !bytes
                .windows(b"filesystem sentinel value".len())
                .any(|window| window == b"filesystem sentinel value")
        );
    }

    #[test]
    fn key_source_trait_contract_returns_key_material() {
        struct TestSource;
        impl SealKeySource for TestSource {
            fn read_key(&self) -> Result<Vec<u8>> {
                Ok(b"fixture-key".to_vec())
            }
        }

        let source: &dyn SealKeySource = &TestSource;
        assert_eq!(source.read_key().unwrap(), b"fixture-key");
    }

    #[test]
    fn wrong_managed_secret_key_is_denied() {
        let sealed = seal(b"sentinel secret", b"first-key-material").unwrap();
        assert!(
            unseal(&sealed, b"different-key-material")
                .unwrap_err()
                .to_string()
                .contains("denied")
        );
    }
}
