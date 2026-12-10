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
    io::{Read, Write},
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
        let path = path.as_ref();
        fs::create_dir_all(path)?;
        let metadata = fs::symlink_metadata(path)?;
        ensure!(metadata.is_dir(), "object store root must be a directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        // Retrying initialization must also complete the parent boundary if
        // an earlier open created this directory and failed before returning.
        sync_directory(path)?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        sync_directory(parent)?;
        Ok(Self {
            root: path.to_path_buf(),
        })
    }

    /// Adds an object, deduplicating an existing object with the same digest.
    /// Failed writes attempt to remove their private staging file; a failed
    /// cleanup may leave a staging entry, which collection ignores.
    pub fn put(&self, bytes: &[u8]) -> Result<Digest> {
        self.put_with_writer(bytes, |file, bytes| file.write_all(bytes))
    }

    fn put_with_writer(
        &self,
        bytes: &[u8],
        write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
    ) -> Result<Digest> {
        let digest = Digest::of(bytes);
        let destination = self.root.join(digest.hash());
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                let existing = self.read(&digest)?;
                ensure!(existing == bytes, "existing object differs from its digest");
                // A prior put can publish the name and then fail to sync its
                // parent. A retry acknowledges it only after syncing again.
                sync_directory(&self.root)?;
                return Ok(digest);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let (temporary, mut file) = loop {
            let serial = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
            let path = self
                .root
                .join(format!(".tmp-{}-{serial}", std::process::id()));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => break (path, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        if let Err(error) = write(&mut file, bytes).and_then(|()| file.sync_all()) {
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
        // The file contents were synced before publication. Persist the name
        // and staging-file removal before acknowledging the put.
        sync_directory(&self.root)?;
        Ok(digest)
    }

    /// Reads an object and rejects content that no longer matches its digest.
    pub fn read(&self, digest: &Digest) -> Result<Vec<u8>> {
        let path = self.root.join(digest.hash());
        let path_metadata = fs::symlink_metadata(&path)?;
        ensure!(
            path_metadata.is_file(),
            "stored object is not a regular file"
        );
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(&path)?;
        let file_type = file.metadata()?.file_type();
        ensure!(
            file_type.is_file() && !file_type.is_symlink(),
            "stored object is not a regular file"
        );
        let max_size = u64::try_from(digest.size_bytes())?
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("object size exceeds the supported read bound"))?;
        let mut bytes = Vec::new();
        file.take(max_size).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == u64::try_from(digest.size_bytes())?,
            "stored object has unexpected size: {}",
            digest.hash()
        );
        ensure!(
            Digest::of(&bytes) == *digest,
            "stored object failed digest verification: {}",
            digest.hash()
        );
        Ok(bytes)
    }

    /// Removes stored objects not named by `referenced` and returns the count.
    ///
    /// Callers must exclude object publication and reference changes for the
    /// entire interval from taking the live-digest snapshot through this sweep.
    pub fn collect_garbage(&self, referenced: &[Digest]) -> Result<usize> {
        let referenced = referenced.iter().map(Digest::hash).collect::<BTreeSet<_>>();
        let mut removed = 0;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(hash) = name.to_str() else {
                continue;
            };
            if !is_digest_hash(hash) || referenced.contains(hash) || !entry.file_type()?.is_file() {
                continue;
            }
            fs::remove_file(entry.path())?;
            removed += 1;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::{Digest, ObjectStore, inject_directory_sync_failure};
    use std::{fs, io::Write, sync::mpsc, thread};

    #[test]
    fn cas_partial_write_invisible() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("store");
        let store = ObjectStore::open(&root).unwrap();
        let bytes = vec![42; 4096];
        let digest = Digest::of(&bytes);
        let destination = root.join(digest.hash());
        let (written_tx, written_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let writer_store = store.clone();
        let writer = thread::spawn(move || {
            writer_store
                .put_with_writer(&bytes, |file, bytes| {
                    let split = bytes.len() / 2;
                    file.write_all(&bytes[..split])?;
                    written_tx.send(()).expect("test receiver remains open");
                    resume_rx.recv().expect("test resumes writer");
                    file.write_all(&bytes[split..])
                })
                .unwrap()
        });

        written_rx.recv().unwrap();
        assert!(!destination.exists());
        resume_tx.send(()).unwrap();
        assert_eq!(writer.join().unwrap(), digest);
        assert_eq!(store.read(&digest).unwrap(), vec![42; 4096]);
    }

    #[cfg(unix)]
    #[test]
    fn open_retry_syncs_parent_after_initialization_failure() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("store");
        inject_directory_sync_failure(parent.path(), 1);

        assert!(ObjectStore::open(&root).is_err());
        assert!(root.is_dir());
        assert!(ObjectStore::open(&root).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn put_retry_syncs_published_object_after_directory_sync_failure() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let digest = Digest::of(b"durable object");
        inject_directory_sync_failure(parent.path(), 1);

        assert!(store.put(b"durable object").is_err());
        assert!(parent.path().join(digest.hash()).is_file());
        assert_eq!(store.put(b"durable object").unwrap(), digest);
    }

    #[cfg(unix)]
    #[test]
    fn open_creates_private_store_root_and_blob() {
        use std::os::unix::fs::PermissionsExt;

        let parent = tempfile::tempdir().unwrap();
        fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let root = parent.path().join("store");
        let store = ObjectStore::open(&root).unwrap();
        let digest = store.put(b"private").unwrap();

        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(root.join(digest.hash()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn read_rejects_non_regular_objects() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("store");
        let store = ObjectStore::open(&root).unwrap();
        let digest = Digest::of(b"payload");
        fs::create_dir(root.join(digest.hash())).unwrap();

        assert!(store.read(&digest).is_err());
    }

    #[test]
    fn read_rejects_oversized_objects() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("store");
        let store = ObjectStore::open(&root).unwrap();
        let digest = Digest::of(b"payload");
        fs::write(root.join(digest.hash()), b"payload plus unexpected bytes").unwrap();

        assert!(store.read(&digest).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn read_rejects_symlink_objects() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("store");
        let store = ObjectStore::open(&root).unwrap();
        let target = parent.path().join("target");
        fs::write(&target, b"payload").unwrap();
        let digest = Digest::of(b"payload");
        std::os::unix::fs::symlink(target, root.join(digest.hash())).unwrap();

        assert!(store.read(&digest).is_err());
    }
}

fn is_digest_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(test)]
    injected_sync_failure(path)?;
    use std::os::unix::fs::OpenOptionsExt;
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    ensure!(directory.metadata()?.is_dir(), "sync target is not a directory");
    directory.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_DIRECTORY_SYNC: std::cell::RefCell<Option<(PathBuf, usize)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn inject_directory_sync_failure(path: &Path, occurrence: usize) {
    FAIL_DIRECTORY_SYNC.with(|fault| *fault.borrow_mut() = Some((path.to_owned(), occurrence)));
}

#[cfg(test)]
fn injected_sync_failure(path: &Path) -> Result<()> {
    use anyhow::bail;
    FAIL_DIRECTORY_SYNC.with(|fault| {
        let mut fault = fault.borrow_mut();
        let Some((target, remaining)) = fault.as_mut() else {
            return Ok(());
        };
        if target != path {
            return Ok(());
        }
        if *remaining > 1 {
            *remaining -= 1;
            return Ok(());
        }
        *fault = None;
        bail!("injected directory sync failure: {}", path.display())
    })
}

// Protobuf field numbers follow build.bazel.remote.execution.v2.
// Job JSON uses the same hash and size, with a numeric sizeBytes.
// Schemars 1 follows `Digest`'s `serde(try_from = "WireDigest")`, so the published schema is generated from this
// type: keep it named `Digest` and carry the same constraints `Digest::try_from` enforces.
#[derive(Clone, PartialEq, Message, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schemars(rename = "Digest")]
struct WireDigest {
    #[prost(string, tag = "1")]
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    hash: String,
    #[prost(int64, tag = "2")]
    #[schemars(range(min = 0))]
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
