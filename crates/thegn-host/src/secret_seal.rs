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

const KEY_SOURCE_FORMS: &str = "key_source must be env:NAME, file:PATH, systemd-creds:NAME, aws-secretsmanager:SECRET_ID or aws-kms:PATH";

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
        _ => return Err(KEY_SOURCE_FORMS.to_string()),
    })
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
