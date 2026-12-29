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

/// Names the inherited descriptor that carries secrets in place of the initial
/// environment. Written by `nix/server-secret-handoff.sh`.
#[cfg(unix)]
const ENV_HANDOFF_FD_VAR: &str = "THEGN_ENV_HANDOFF_FD";
/// Upper bound on the handed-off records, in bytes.
#[cfg(unix)]
const MAX_ENV_HANDOFF_BYTES: u64 = 1024 * 1024;

/// Take over the secrets a launcher passed through an inherited descriptor.
///
/// Linux keeps the environment a process was exec'd with readable to its own
/// uid in `/proc/<pid>/environ`, and `remove_var` does not clear it. Variables
/// set after startup live on the heap and never show up there, so a secret that
/// arrives this way works like an ordinary variable without being exposed.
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
    for (name, value) in parse_env_handoff(&read_env_handoff(fd)?)? {
        // SAFETY: as above; parsing refused empty names and `=` or NUL in them.
        unsafe { std::env::set_var(name, value) };
    }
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

/// Read seal key material from an environment variable.
///
/// The variable is removed so children do not inherit it. That does not clear
/// this process's own `/proc/<pid>/environ`: a launcher that shares its uid
/// with untrusted processes must use the descriptor handoff.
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
        let key =
            thegn_core::fsperm::read_worker_secret_file(&self.0, 64 * 1024).map_err(|error| {
                anyhow::anyhow!("seal key file is unavailable or denied: {error:?}")
            })?;
        if key.trim().is_empty() {
            bail!("seal key file contains no key material");
        }
        Ok(key.into_bytes())
    }
}

/// Read seal key material from a systemd service credential
/// (`LoadCredential=` or `LoadCredentialEncrypted=`, typically sealed with
/// `systemd-creds encrypt`), found under `$CREDENTIALS_DIRECTORY`.
pub(crate) struct SystemdCredsSealKeySource(pub(crate) String);

impl SystemdCredsSealKeySource {
    fn read_from(&self, directory: Option<std::ffi::OsString>) -> Result<Vec<u8>> {
        let name = self.0.as_str();
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
            bail!("systemd credential name {name:?} is not a plain file name");
        }
        let directory = directory
            .map(std::path::PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .context(
                "CREDENTIALS_DIRECTORY is unset; run thegn under a systemd unit with LoadCredentialEncrypted=",
            )?;
        let key = thegn_core::fsperm::read_private_secret_file(&directory.join(name), 64 * 1024)
            .map_err(|error| {
                anyhow::anyhow!("systemd credential {name} is unavailable or denied: {error:?}")
            })?;
        if key.is_empty() {
            bail!("systemd credential {name} contains no key material");
        }
        Ok(key.into_bytes())
    }
}

impl SealKeySource for SystemdCredsSealKeySource {
    fn read_key(&self) -> Result<Vec<u8>> {
        self.read_from(std::env::var_os("CREDENTIALS_DIRECTORY"))
    }
}

/// Read seal key material from an AWS Secrets Manager secret (name or ARN),
/// using the instance, task or environment AWS credentials.
pub(crate) struct AwsSecretsManagerSealKeySource(pub(crate) String);

impl SealKeySource for AwsSecretsManagerSealKeySource {
    fn read_key(&self) -> Result<Vec<u8>> {
        thegn_svc::aws_key::fetch_key(&thegn_svc::aws_key::AwsKeyRequest::SecretsManager(
            self.0.clone(),
        ))
        .context("AWS Secrets Manager seal key is unavailable")
    }
}

/// Read seal key material by decrypting a KMS ciphertext file with
/// `kms:Decrypt`. The file holds the `CiphertextBlob` from `aws kms encrypt`,
/// either raw or as the base64 text `--output text` prints.
pub(crate) struct AwsKmsSealKeySource(pub(crate) std::path::PathBuf);

const MAX_KMS_CIPHERTEXT_BYTES: u64 = 64 * 1024;

impl AwsKmsSealKeySource {
    fn ciphertext(&self) -> Result<Vec<u8>> {
        use std::io::Read as _;
        let file = thegn_core::fsperm::open_regular_file_nofollow(&self.0)
            .with_context(|| format!("KMS ciphertext file {} is unreadable", self.0.display()))?;
        let mut bytes = Vec::new();
        file.take(MAX_KMS_CIPHERTEXT_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("KMS ciphertext file {} is unreadable", self.0.display()))?;
        if bytes.len() as u64 > MAX_KMS_CIPHERTEXT_BYTES {
            bail!(
                "KMS ciphertext file {} exceeds {MAX_KMS_CIPHERTEXT_BYTES} bytes",
                self.0.display()
            );
        }
        Ok(decode_kms_ciphertext(bytes))
    }
}

/// Base64 text (from `--output text`) decodes to the blob; anything else is
/// taken as the raw blob (from `fileb://` round trips).
fn decode_kms_ciphertext(bytes: Vec<u8>) -> Vec<u8> {
    use base64::Engine as _;
    let decoded = std::str::from_utf8(&bytes)
        .ok()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok());
    decoded.unwrap_or(bytes)
}

impl SealKeySource for AwsKmsSealKeySource {
    fn read_key(&self) -> Result<Vec<u8>> {
        let ciphertext = self.ciphertext()?;
        if ciphertext.is_empty() {
            bail!("KMS ciphertext file {} is empty", self.0.display());
        }
        thegn_svc::aws_key::fetch_key(&thegn_svc::aws_key::AwsKeyRequest::KmsDecrypt(ciphertext))
            .context("AWS KMS seal key is unavailable")
    }
}

const KEY_SOURCE_FORMS: &str = "key_source must be env:NAME, file:PATH, systemd-creds:NAME, aws-secretsmanager:SECRET_ID, aws-kms:PATH or keychain:ACCOUNT";

/// Parse a `[secrets].key_source` value into its source without reading it.
fn parse_source(value: &str) -> std::result::Result<Box<dyn SealKeySource>, String> {
    let (scheme, operand) = value.split_once(':').unwrap_or(("", ""));
    let operand = operand.trim();
    if operand.is_empty() {
        return Err(KEY_SOURCE_FORMS.to_string());
    }
    Ok(match scheme {
        "env" => Box::new(EnvSealKeySource(operand.to_string())),
        "file" => Box::new(FileSealKeySource(
            thegn_core::util::expand_tilde(operand).into(),
        )),
        "systemd-creds" => Box::new(SystemdCredsSealKeySource(operand.to_string())),
        "aws-secretsmanager" => Box::new(AwsSecretsManagerSealKeySource(operand.to_string())),
        "aws-kms" => Box::new(AwsKmsSealKeySource(
            thegn_core::util::expand_tilde(operand).into(),
        )),
        "keychain" => Box::new(KeychainSealKeySource::login(operand)),
        _ => return Err(KEY_SOURCE_FORMS.to_string()),
    })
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

/// Install the configured source once, before host threads can start.
///
/// The AWS sources make blocking network calls here, during startup and before
/// the async runtime exists; a failure leaves sealing unavailable with the
/// reason, exactly like an unreadable file source.
pub(crate) fn install(configured: Option<&str>) {
    let material = configured.map(|value| {
        parse_source(value)?
            .read_key()
            .map_err(|error| format!("{error:#}"))
    });
    // Another key source (or none) leaves the documented variable unread, and
    // every child would then show it in its own /proc/<pid>/environ.
    // SAFETY: as in EnvSealKeySource, no thread has started yet.
    unsafe { std::env::remove_var("THEGN_SEAL_KEY") };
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
        assert!(parse_source("keychain:build-host-1").is_ok());
        assert!(parse_source("env:THEGN_SEAL_KEY").is_ok());
        for invalid in ["keychain:", "keychain:  ", "vault:x", "nothing"] {
            let error = parse_source(invalid).err().unwrap();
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
    fn key_source_forms_parse_and_unknown_schemes_are_refused() {
        for value in [
            "env:THEGN_SEAL_KEY",
            "file:/run/thegn/seal.key",
            "systemd-creds:thegn-seal",
            "aws-secretsmanager:thegn/seal",
            "aws-secretsmanager:arn:aws:secretsmanager:us-east-1:000000000000:secret:seal",
            "aws-kms:/data/seal.key.kms",
        ] {
            assert!(parse_source(value).is_ok(), "{value}");
        }
        for value in ["", "env:", "aws-kms: ", "vault:seal", "plain"] {
            let error = parse_source(value).err().expect(value);
            assert!(error.contains("aws-secretsmanager:SECRET_ID"), "{error}");
        }
    }

    #[cfg(unix)]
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

    #[test]
    fn systemd_credential_is_read_from_the_credentials_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn-seal");
        std::fs::write(&path, "systemd-fixture-key\n").unwrap();
        // systemd hands services their credentials read-only to the owner.
        if thegn_core::fsperm::set_mode_for_test(&path, 0o400).is_err() {
            return;
        }
        let source = SystemdCredsSealKeySource("thegn-seal".to_string());
        assert_eq!(
            source.read_from(Some(dir.path().into())).unwrap(),
            b"systemd-fixture-key"
        );

        thegn_core::fsperm::set_mode_for_test(&path, 0o644).unwrap();
        assert!(source.read_from(Some(dir.path().into())).is_err());

        let unset = source.read_from(None).unwrap_err().to_string();
        assert!(unset.contains("CREDENTIALS_DIRECTORY"), "{unset}");
        let relative = source.read_from(Some("relative/dir".into())).unwrap_err();
        assert!(relative.to_string().contains("CREDENTIALS_DIRECTORY"));

        let escape = SystemdCredsSealKeySource("../thegn-seal".to_string());
        assert!(escape.read_from(Some(dir.path().into())).is_err());
    }

    #[test]
    fn kms_ciphertext_file_accepts_base64_text_or_raw_blob() {
        use base64::Engine as _;
        let raw = vec![0x01, 0x02, 0xff, 0x00, 0x80];
        let text = base64::engine::general_purpose::STANDARD.encode(&raw);
        assert_eq!(decode_kms_ciphertext(format!("{text}\n").into_bytes()), raw);
        assert_eq!(decode_kms_ciphertext(raw.clone()), raw);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seal.key.kms");
        std::fs::write(&path, vec![b'A'; MAX_KMS_CIPHERTEXT_BYTES as usize + 4]).unwrap();
        let error = AwsKmsSealKeySource(path).ciphertext().unwrap_err();
        assert!(error.to_string().contains("exceeds"), "{error}");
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
