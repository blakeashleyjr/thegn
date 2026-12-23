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

/// Install the configured source once, before host threads can start.
pub(crate) fn install(configured: Option<&str>) {
    let material = configured.map(|value| {
        let (scheme, operand) = value.split_once(':').unwrap_or(("", ""));
        let source: Box<dyn SealKeySource> = match scheme {
            "env" if !operand.trim().is_empty() => {
                Box::new(EnvSealKeySource(operand.trim().to_string()))
            }
            "file" if !operand.trim().is_empty() => {
                let path = thegn_core::util::expand_tilde(operand.trim());
                Box::new(FileSealKeySource(path.into()))
            }
            _ => return Err("key_source must be env:NAME or file:PATH".to_string()),
        };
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
