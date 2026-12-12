//! Validation for decoded private-workspace candidate entries.
//!
//! This boundary consumes only caller-owned readers and metadata. It does not
//! open paths, persist candidate bytes, or depend on broker storage.

use sha2::{Digest, Sha256};
use std::{collections::HashSet, io::Read};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Regular,
    Symlink,
    Hardlink,
    Special,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EntryMetadata {
    pub(crate) path: String,
    pub(crate) kind: EntryKind,
    pub(crate) size_bytes: u64,
    /// Lowercase hexadecimal SHA-256 digest of the decoded file bytes.
    pub(crate) sha256: String,
    /// Number of source bytes attributed to this entry before expansion.
    pub(crate) encoded_size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) max_files: usize,
    pub(crate) max_file_bytes: u64,
    pub(crate) max_total_bytes: u64,
    /// Maximum decoded-to-encoded size multiplier.
    pub(crate) max_expansion_ratio: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedEntry {
    pub(crate) path: String,
    pub(crate) size_bytes: u64,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidationSummary {
    pub(crate) entries: Vec<ValidatedEntry>,
    pub(crate) total_bytes: u64,
}

/// Validate candidate metadata while consuming each decoded content reader.
///
/// Paths use portable slash-separated names, and aliases are detected using
/// NFC normalization plus lowercase comparison. Each reader is consumed at
/// most through one byte beyond the applicable limit so oversized input is
/// rejected without unbounded buffering.
pub(crate) fn validate_candidate<R: Read>(
    entries: impl IntoIterator<Item = (EntryMetadata, R)>,
    limits: Limits,
) -> Result<ValidationSummary, String> {
    let mut seen = HashSet::new();
    let mut validated = Vec::new();
    let mut total_bytes = 0_u64;
    let mut total_encoded_bytes = 0_u64;

    for (metadata, mut reader) in entries {
        if validated.len() >= limits.max_files {
            return Err(format!(
                "candidate exceeds file-count limit {}",
                limits.max_files
            ));
        }
        let path = validate_path(&metadata.path)?;
        let alias = alias_key(&path);
        if has_destination_collision(&seen, &alias) {
            return Err(format!(
                "candidate contains duplicate destination name {:?}",
                path
            ));
        }
        seen.insert(alias);
        if metadata.kind != EntryKind::Regular {
            return Err(format!("candidate entry {:?} is not a regular file", path));
        }
        validate_digest(&metadata.sha256)?;
        if metadata.size_bytes > limits.max_file_bytes {
            return Err(format!(
                "candidate file {:?} exceeds per-file byte limit",
                path
            ));
        }
        let next_total = total_bytes
            .checked_add(metadata.size_bytes)
            .ok_or_else(|| "candidate total byte count overflow".to_string())?;
        if next_total > limits.max_total_bytes {
            return Err("candidate exceeds total byte limit".to_string());
        }
        let next_encoded = total_encoded_bytes
            .checked_add(metadata.encoded_size_bytes)
            .ok_or_else(|| "candidate encoded byte count overflow".to_string())?;
        if !within_expansion_limit(
            metadata.size_bytes,
            metadata.encoded_size_bytes,
            limits.max_expansion_ratio,
        ) || !within_expansion_limit(next_total, next_encoded, limits.max_expansion_ratio)
        {
            return Err("candidate exceeds expansion limit".to_string());
        }

        let actual_digest =
            consume_and_hash(&mut reader, metadata.size_bytes, limits.max_file_bytes)?;
        if actual_digest.0 != metadata.size_bytes {
            return Err(format!(
                "candidate file {:?} size does not match metadata",
                path
            ));
        }
        if actual_digest.1 != metadata.sha256 {
            return Err(format!(
                "candidate file {:?} digest does not match metadata",
                path
            ));
        }

        total_bytes = next_total;
        total_encoded_bytes = next_encoded;
        validated.push(ValidatedEntry {
            path,
            size_bytes: metadata.size_bytes,
            sha256: metadata.sha256,
        });
    }

    Ok(ValidationSummary {
        entries: validated,
        total_bytes,
    })
}

fn validate_path(value: &str) -> Result<String, String> {
    use std::path::{Component, Path};

    if value.is_empty() || value.contains('\\') || value.chars().any(char::is_control) {
        return Err(format!("candidate path {value:?} is malformed"));
    }
    let path = Path::new(value);
    if path.is_absolute()
        || path.components().count() == 0
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!(
            "candidate path {value:?} is not canonical relative path"
        ));
    }
    let joined = path
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    if joined != value {
        return Err(format!(
            "candidate path {value:?} is not canonical relative path"
        ));
    }
    for component in value.split('/') {
        let protected = component.to_lowercase();
        if protected == ".git" || protected == ".thegn" {
            return Err(format!("candidate path {value:?} names protected metadata"));
        }
        if component.ends_with(' ')
            || component.ends_with('.')
            || component
                .chars()
                .any(|ch| matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
            || is_windows_device_name(component)
        {
            return Err(format!(
                "candidate path {value:?} is unsupported on a destination"
            ));
        }
    }
    Ok(value.to_string())
}

fn is_windows_device_name(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
}

fn alias_key(path: &str) -> String {
    path.nfc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .nfc()
        .collect()
}

fn has_destination_collision(seen: &HashSet<String>, alias: &str) -> bool {
    if seen.contains(alias) {
        return true;
    }
    let mut prefix = String::new();
    for component in alias.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(component);
        if prefix != alias && seen.contains(&prefix) {
            return true;
        }
    }
    let descendant_prefix = format!("{alias}/");
    seen.iter()
        .any(|existing| existing.starts_with(&descendant_prefix))
}

fn validate_digest(digest: &str) -> Result<(), String> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("candidate metadata has malformed SHA-256 digest".to_string());
    }
    Ok(())
}

fn within_expansion_limit(decoded: u64, encoded: u64, max_ratio: u64) -> bool {
    if decoded == 0 {
        return true;
    }
    encoded != 0 && decoded <= encoded.saturating_mul(max_ratio)
}

fn consume_and_hash(
    reader: &mut impl Read,
    declared_size: u64,
    max_file_bytes: u64,
) -> Result<(u64, String), String> {
    let byte_limit = declared_size.min(max_file_bytes);
    let read_limit = byte_limit.saturating_add(1);
    let mut limited = reader.take(read_limit);
    let mut hasher = Sha256::new();
    let mut consumed = 0_u64;
    let mut buffer = [0_u8; 8192];
    loop {
        let count = limited
            .read(&mut buffer)
            .map_err(|error| format!("candidate content read failed: {error}"))?;
        if count == 0 {
            break;
        }
        consumed += count as u64;
        if consumed > byte_limit {
            return Err("candidate file exceeds declared or per-file byte limit".to_string());
        }
        hasher.update(&buffer[..count]);
    }
    Ok((consumed, hex_digest(&hasher.finalize())))
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 0x0f) as usize] as char);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const FIXTURE: &[u8] = b"\0private-workspace\xffbinary\n";
    const FIXTURE_HASH: &str = "dff52127281ecc51cb56dcb36546a4231e2576084449e5db14c17339f17c14d8";

    fn limits() -> Limits {
        Limits {
            max_files: 2,
            max_file_bytes: 32,
            max_total_bytes: 48,
            max_expansion_ratio: 4,
        }
    }

    fn metadata(path: &str, bytes: &[u8]) -> EntryMetadata {
        EntryMetadata {
            path: path.to_string(),
            kind: EntryKind::Regular,
            size_bytes: bytes.len() as u64,
            sha256: if bytes == FIXTURE {
                FIXTURE_HASH.to_string()
            } else {
                hex_digest(&Sha256::digest(bytes))
            },
            encoded_size_bytes: bytes.len() as u64,
        }
    }

    fn validate_one(
        meta: EntryMetadata,
        bytes: &[u8],
        limits: Limits,
    ) -> Result<ValidationSummary, String> {
        validate_candidate([(meta, Cursor::new(bytes.to_vec()))], limits)
    }

    #[test]
    fn accepts_binary_fixture_at_exact_file_and_total_limits() {
        let mut maximum = limits();
        maximum.max_file_bytes = FIXTURE.len() as u64;
        maximum.max_total_bytes = FIXTURE.len() as u64;
        let result = validate_one(metadata("src/data.bin", FIXTURE), FIXTURE, maximum).unwrap();
        assert_eq!(result.total_bytes, FIXTURE.len() as u64);
        assert_eq!(result.entries[0].path, "src/data.bin");
        assert_eq!(result.entries[0].sha256, FIXTURE_HASH);
    }

    #[test]
    fn rejects_malformed_metadata_and_unsafe_entry_kinds() {
        let cases = [
            (
                "malformed digest",
                EntryKind::Regular,
                "file",
                "abc",
                &b"file"[..],
            ),
            (
                "traversal",
                EntryKind::Regular,
                "../escape",
                "valid",
                &b"file"[..],
            ),
            (
                "absolute",
                EntryKind::Regular,
                "/etc/passwd",
                "valid",
                &b"file"[..],
            ),
            ("symlink", EntryKind::Symlink, "link", "valid", &b"file"[..]),
            (
                "hardlink",
                EntryKind::Hardlink,
                "hard",
                "valid",
                &b"file"[..],
            ),
            ("special", EntryKind::Special, "pipe", "valid", &b"file"[..]),
        ];
        for (name, kind, path, digest, bytes) in cases {
            let mut entry = metadata(path, bytes);
            entry.kind = kind;
            if digest != "valid" {
                entry.sha256 = digest.to_string();
            }
            assert!(validate_one(entry, bytes, limits()).is_err(), "{name}");
        }
    }

    #[test]
    fn rejects_protected_paths_and_destination_aliases() {
        for path in [
            ".git/config",
            ".GIT/config",
            ".thegn/state",
            "CON.txt",
            "bad.",
            "bad ",
        ] {
            assert!(
                validate_one(metadata(path, b"x"), b"x", limits()).is_err(),
                "{path}"
            );
        }
        let entries = [
            (metadata("Readme", b"a"), Cursor::new(b"a".to_vec())),
            (metadata("README", b"b"), Cursor::new(b"b".to_vec())),
        ];
        assert!(validate_candidate(entries, limits()).is_err());

        let entries = [
            (
                metadata("caf\u{00e9}.txt", b"a"),
                Cursor::new(b"a".to_vec()),
            ),
            (
                metadata("cafe\u{0301}.txt", b"b"),
                Cursor::new(b"b".to_vec()),
            ),
        ];
        assert!(validate_candidate(entries, limits()).is_err());

        let entries = [
            (metadata("directory/file", b"a"), Cursor::new(b"a".to_vec())),
            (metadata("directory", b"b"), Cursor::new(b"b".to_vec())),
        ];
        assert!(validate_candidate(entries, limits()).is_err());
    }

    #[test]
    fn rejects_size_digest_and_each_limit_above_boundary() {
        let mut bad_size = metadata("size", b"data");
        bad_size.size_bytes += 1;
        assert!(validate_one(bad_size, b"data", limits()).is_err());

        let mut bad_digest = metadata("digest", b"data");
        bad_digest.sha256 = hex_digest(&Sha256::digest(b"else"));
        assert!(validate_one(bad_digest, b"data", limits()).is_err());

        let mut file_limit = limits();
        file_limit.max_file_bytes = 3;
        assert!(validate_one(metadata("file", b"four"), b"four", file_limit).is_err());

        let mut total_limit = limits();
        total_limit.max_total_bytes = 3;
        assert!(validate_one(metadata("total", b"four"), b"four", total_limit).is_err());

        let many = [
            (metadata("one", b"a"), Cursor::new(b"a".to_vec())),
            (metadata("two", b"b"), Cursor::new(b"b".to_vec())),
            (metadata("three", b"c"), Cursor::new(b"c".to_vec())),
        ];
        assert!(validate_candidate(many, limits()).is_err());

        let mut expansion = metadata("expanded", b"12345");
        expansion.encoded_size_bytes = 1;
        assert!(validate_one(expansion, b"12345", limits()).is_err());
    }

    #[test]
    fn accepts_file_count_size_total_and_expansion_at_boundaries() {
        let mut boundary = Limits {
            max_files: 1,
            max_file_bytes: 4,
            max_total_bytes: 4,
            max_expansion_ratio: 4,
        };
        let at_boundary = metadata("boundary", b"1234");
        assert!(validate_one(at_boundary, b"1234", boundary).is_ok());
        boundary.max_files = 2;
        boundary.max_total_bytes = 8;
        let entries = [
            (metadata("one", b"1234"), Cursor::new(b"1234".to_vec())),
            (metadata("two", b"5678"), Cursor::new(b"5678".to_vec())),
        ];
        assert!(validate_candidate(entries, boundary).is_ok());
        let mut expansion = metadata("ratio", b"1234");
        expansion.encoded_size_bytes = 1;
        assert!(validate_one(expansion, b"1234", boundary).is_ok());
    }
}
