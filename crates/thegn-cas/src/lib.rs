//! SHA-256 CAS identities and canonical REAPI Directory encoding.

mod capture;

pub use capture::{CapturePolicy, CapturedRoot, capture_worktree};

use anyhow::{Result, ensure};
use prost::Message;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "WireDigest", deny_unknown_fields, rename_all = "camelCase")]
pub struct Digest {
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    hash: String,
    #[schemars(range(min = 0))]
    size_bytes: i64,
}

impl Digest {
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            hash: hex::encode(Sha256::digest(bytes)),
            size_bytes: i64::try_from(bytes.len()).expect("slice length fits isize"),
        }
    }

    pub fn hash(&self) -> &str {
        &self.hash
    }

    pub fn size_bytes(&self) -> i64 {
        self.size_bytes
    }
}

/// A filesystem-backed store of immutable, SHA-256-addressed objects.
#[derive(Debug, Clone)]
pub struct ObjectStore {
    root: PathBuf,
}

impl ObjectStore {
    /// Opens a store, creating its directory when needed.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        fs::create_dir_all(path.as_ref())?;
        Ok(Self {
            root: path.as_ref().to_path_buf(),
        })
    }

    /// Adds an object, deduplicating an existing object with the same digest.
    pub fn put(&self, bytes: &[u8]) -> Result<Digest> {
        let digest = Digest::of(bytes);
        let destination = self.root.join(digest.hash());
        let (temporary, mut file) = loop {
            let serial = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
            let path = self.root.join(format!(".tmp-{}-{serial}", std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => break (path, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            drop(fs::remove_file(&temporary));
            return Err(error.into());
        }
        drop(file);

        let linked = match fs::hard_link(&temporary, &destination) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                self.read(&digest).and_then(|existing| {
                    ensure!(existing == bytes, "existing object differs from its digest");
                    Ok(())
                })
            }
            Err(error) => Err(error.into()),
        };
        let cleanup = fs::remove_file(temporary);
        linked?;
        cleanup?;
        Ok(digest)
    }

    /// Reads an object and rejects content that no longer matches its digest.
    pub fn read(&self, digest: &Digest) -> Result<Vec<u8>> {
        let bytes = fs::read(self.root.join(digest.hash()))?;
        ensure!(
            Digest::of(&bytes) == *digest,
            "stored object failed digest verification: {}",
            digest.hash()
        );
        Ok(bytes)
    }

    /// Removes stored objects not named by `referenced` and returns the count.
    pub fn collect_garbage(&self, referenced: &[Digest]) -> Result<usize> {
        let referenced = referenced
            .iter()
            .map(Digest::hash)
            .collect::<BTreeSet<_>>();
        let mut removed = 0;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(hash) = name.to_str() else {
                continue;
            };
            if !is_digest_hash(hash)
                || referenced.contains(hash)
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            fs::remove_file(entry.path())?;
            removed += 1;
        }
        Ok(removed)
    }
}

fn is_digest_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

// Protobuf field numbers follow build.bazel.remote.execution.v2.
// Job JSON uses the same hash and size, with a numeric sizeBytes.
#[derive(Clone, PartialEq, Message, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct WireDigest {
    #[prost(string, tag = "1")]
    hash: String,
    #[prost(int64, tag = "2")]
    size_bytes: i64,
}

impl TryFrom<WireDigest> for Digest {
    type Error = anyhow::Error;

    fn try_from(value: WireDigest) -> Result<Self> {
        ensure!(value.size_bytes >= 0, "sizeBytes must be nonnegative");
        ensure!(
            value.hash.len() == 64
                && value
                    .hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "hash must be a lowercase SHA-256 hex digest"
        );
        Ok(Self {
            hash: value.hash,
            size_bytes: value.size_bytes,
        })
    }
}

impl From<Digest> for WireDigest {
    fn from(digest: Digest) -> Self {
        Self {
            hash: digest.hash,
            size_bytes: digest.size_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    File { digest: Digest, executable: bool },
    Directory(Digest),
    Symlink { target: String },
}

#[derive(Clone, PartialEq, Message)]
struct FileNode {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, required, tag = "2")]
    digest: WireDigest,
    #[prost(bool, tag = "4")]
    is_executable: bool,
}

#[derive(Clone, PartialEq, Message)]
struct DirectoryNode {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, required, tag = "2")]
    digest: WireDigest,
}

#[derive(Clone, PartialEq, Message)]
struct SymlinkNode {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    target: String,
}

#[derive(Clone, PartialEq, Message)]
struct Directory {
    #[prost(message, repeated, tag = "1")]
    files: Vec<FileNode>,
    #[prost(message, repeated, tag = "2")]
    directories: Vec<DirectoryNode>,
    #[prost(message, repeated, tag = "3")]
    symlinks: Vec<SymlinkNode>,
}

/// Encodes one directory of an already captured tree. Capture and extraction must
/// check symlink resolution against the full tree, including intermediate links.
pub fn encode_directory(mut entries: Vec<(String, Entry)>) -> Result<Vec<u8>> {
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    ensure!(
        !entries.windows(2).any(|pair| pair[0].0 == pair[1].0),
        "duplicate directory entry"
    );
    let mut directory = Directory::default();
    for (name, entry) in entries {
        ensure!(
            !matches!(name.as_str(), "" | "." | "..") && !name.contains(['/', '\\', '\0', ':']),
            "invalid portable directory entry {name:?}"
        );
        match entry {
            Entry::File { digest, executable } => directory.files.push(FileNode {
                name,
                digest: digest.into(),
                is_executable: executable,
            }),
            Entry::Directory(digest) => directory.directories.push(DirectoryNode {
                name,
                digest: digest.into(),
            }),
            Entry::Symlink { target } => {
                ensure!(
                    !target.is_empty()
                        && !target.starts_with('/')
                        && !target.contains(['\\', '\0', ':']),
                    "expected a relative symlink target"
                );
                directory.symlinks.push(SymlinkNode { name, target });
            }
        }
    }
    Ok(directory.encode_to_vec())
}
