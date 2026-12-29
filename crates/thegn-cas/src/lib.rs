//! SHA-256 CAS identities and canonical REAPI Directory encoding.

mod capture;

pub use capture::{CapturePolicy, CapturedRoot, capture_worktree};

use anyhow::{Result, ensure};
use prost::Message;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);
static STORE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();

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

#[derive(Debug)]
struct ObjectMismatch(&'static str);

impl std::fmt::Display for ObjectMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ObjectMismatch {}

fn is_object_mismatch(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ObjectMismatch>().is_some()
}

/// A filesystem-backed store of immutable, SHA-256-addressed objects.
#[derive(Debug, Clone)]
pub struct ObjectStore {
    root: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl ObjectStore {
    /// Opens a store, creating its directory when needed.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let normalized = path.components().collect::<PathBuf>();
        let path = normalized.as_path();
        fs::create_dir_all(path)?;
        let metadata = fs::symlink_metadata(path)?;
        ensure!(metadata.is_dir(), "object store root must be a directory");
        let path = fs::canonicalize(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        // Retrying initialization must also complete the parent boundary if
        // an earlier open created this directory and failed before returning.
        sync_directory(&path)?;
        // Sync each ancestor edge, including ancestors created by an earlier
        // failed initialization. Canonicalization resolves symlinked parents.
        // An ancestor can be traversable but unreadable (mode 0711), so opening
        // it to sync fails with EACCES; such edges are outside our control.
        let mut boundary = path.as_path();
        while let Some(parent) = boundary.parent() {
            if let Err(error) = sync_directory(parent)
                && !is_permission_denied(&error)
            {
                return Err(error);
            }
            boundary = parent;
            if parent.parent().is_none() {
                break;
            }
        }
        Ok(Self {
            root: path.to_path_buf(),
            lock: store_lock(&path)?,
        })
    }

    /// Adds an object, deduplicating an existing object with the same digest.
    /// An existing object that fails verification is atomically replaced.
    /// Failed writes attempt to remove their private staging file; a failed
    /// cleanup may leave a staging entry, which collection removes once its
    /// writing process has exited.
    pub fn put(&self, bytes: &[u8]) -> Result<Digest> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| anyhow::anyhow!("object store lock poisoned"))?;
        let _process_guard = lock_store_processes(&self.root)?;
        self.put_with_writer(bytes, |file, bytes| file.write_all(bytes))
    }

    fn put_with_writer(
        &self,
        bytes: &[u8],
        write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
    ) -> Result<Digest> {
        let digest = Digest::of(bytes);
        let destination = self.root.join(digest.hash());
        let replace = match fs::symlink_metadata(&destination) {
            Ok(_) => match self.read(&digest) {
                Ok(existing) if existing == bytes => {
                    // A prior put can publish the name and then fail to sync
                    // its parent. A retry acknowledges it only after syncing.
                    sync_directory(&self.root)?;
                    return Ok(digest);
                }
                Ok(_) => anyhow::bail!("existing object has the same digest but different bytes"),
                // Only a confirmed size or digest mismatch authorizes repair.
                Err(error) if is_object_mismatch(&error) => true,
                Err(error) => return Err(error),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let temporary = self.stage(bytes, write)?;
        let published = self.publish(&temporary, &destination, replace, || {
            match self.read(&digest) {
                Ok(existing) if existing == bytes => Ok(true),
                Ok(_) => Err(anyhow::anyhow!(
                    "existing object has the same digest but different bytes"
                )),
                Err(error) if is_object_mismatch(&error) => Ok(false),
                Err(error) => Err(error),
            }
        });
        let cleanup = remove_staging(&temporary);
        published?;
        cleanup?;
        // The file contents were synced before publication. Persist the name
        // and staging-file removal before acknowledging the put.
        sync_directory(&self.root)?;
        Ok(digest)
    }

    /// Writes `bytes` to a private, synced staging file in the store root.
    fn stage(
        &self,
        bytes: &[u8],
        write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
    ) -> Result<PathBuf> {
        let (temporary, mut file) = loop {
            let serial = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
            let path = self
                .root
                .join(format!("{STAGING_PREFIX}{}-{serial}", std::process::id()));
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
        Ok(temporary)
    }

    /// Publishes a synced staging file at `destination`. A new name is linked
    /// so a concurrent valid publication wins; an existing name that fails
    /// `existing_valid` is atomically replaced.
    fn publish(
        &self,
        temporary: &Path,
        destination: &Path,
        replace: bool,
        existing_valid: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        if !replace {
            match fs::hard_link(temporary, destination) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if existing_valid()? {
                        return Ok(());
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        fs::rename(temporary, destination)?;
        Ok(())
    }

    /// Reads an object and rejects content that no longer matches its digest.
    pub fn read(&self, digest: &Digest) -> Result<Vec<u8>> {
        let path = self.root.join(digest.hash());
        #[cfg(test)]
        injected_object_read_failure(&path)?;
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
        if bytes.len() as u64 != u64::try_from(digest.size_bytes())? {
            return Err(anyhow::Error::new(ObjectMismatch(
                "stored object has unexpected size",
            )));
        }
        if Digest::of(&bytes) != *digest {
            return Err(anyhow::Error::new(ObjectMismatch(
                "stored object failed digest verification",
            )));
        }
        Ok(bytes)
    }

    /// Removes stored objects not reachable from `roots` or named by `blobs`,
    /// and returns the count.
    ///
    /// Each root is a Directory digest whose full closure (subdirectories and
    /// files) is kept. `blobs` are kept individually and are never decoded.
    /// Collection fails, removing nothing, when a root or anything it reaches
    /// is missing, corrupt, or not a valid Directory.
    ///
    /// Callers must keep external reference changes stable while this sweep
    /// runs; store pin publication is serialized with the sweep internally.
    pub fn collect_garbage(&self, roots: &[Digest], blobs: &[Digest]) -> Result<usize> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| anyhow::anyhow!("object store lock poisoned"))?;
        let _process_guard = lock_store_processes(&self.root)?;
        let mut referenced = blobs
            .iter()
            .map(|digest| digest.hash().to_owned())
            .collect::<BTreeSet<String>>();
        for root in roots {
            referenced.extend(
                self.verified_closure(root)?
                    .into_iter()
                    .map(|(hash, _)| hash),
            );
        }
        let pins_dir = self.root.join("pins");
        let mut pinned = BTreeSet::new();
        if pins_dir.exists() {
            for entry in fs::read_dir(&pins_dir)? {
                let bytes = fs::read(entry?.path())?;
                for line in bytes
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                {
                    let line = std::str::from_utf8(line)?;
                    let hash = line.split_once(' ').map(|(hash, _)| hash).unwrap_or("");
                    ensure!(is_digest_hash(hash), "invalid pin manifest");
                    pinned.insert(hash.to_owned());
                }
            }
        }
        let mut removed = 0;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(hash) = name.to_str() else {
                continue;
            };
            // Publishers and collection share a cross-process lock. Once GC
            // holds it, no valid staging file has an active publisher, even if
            // PID numbers are ambiguous across the store's PID namespaces.
            if is_staging_name(hash) && entry.file_type()?.is_file() {
                remove_staging(&entry.path())?;
                continue;
            }
            if !is_digest_hash(hash)
                || referenced.contains(hash)
                || pinned.contains(hash)
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            fs::remove_file(entry.path())?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Verifies and durably pins the complete reachable directory closure.
    /// `closure` must contain each root, directory, and file digest exactly once.
    pub fn pin(&self, root: &Digest, closure: &[Digest]) -> Result<()> {
        self.pin_with_writer(root, closure, |file, bytes| file.write_all(bytes))
    }

    fn pin_with_writer(
        &self,
        root: &Digest,
        closure: &[Digest],
        write: impl FnOnce(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
    ) -> Result<()> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| anyhow::anyhow!("object store lock poisoned"))?;
        let _process_guard = lock_store_processes(&self.root)?;
        let verified = self.verified_closure(root)?;
        let supplied = closure
            .iter()
            .map(|digest| (digest.hash.clone(), digest.size_bytes))
            .collect::<BTreeSet<_>>();
        ensure!(
            supplied.len() == closure.len(),
            "duplicate digest in pin closure"
        );
        ensure!(
            supplied == verified,
            "pin closure does not match reachable objects"
        );
        sync_directory(&self.root)?;
        let pins = self.root.join("pins");
        fs::create_dir_all(&pins)?;
        sync_directory(&self.root)?;
        let pin = pins.join(root.hash());
        let manifest = verified
            .iter()
            .map(|(hash, size)| format!("{hash} {size}\n"))
            .collect::<String>();
        let replace = match fs::read(&pin) {
            Ok(existing) if existing == manifest.as_bytes() => {
                sync_directory(&pins)?;
                return Ok(());
            }
            // A manifest truncated by an earlier non-atomic writer is replaced
            // with the closure verified above.
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        // Stage outside `pins/` so collection never parses a partial manifest.
        let temporary = self.stage(manifest.as_bytes(), write)?;
        let published = self.publish(&temporary, &pin, replace, || match fs::read(&pin) {
            Ok(existing) => Ok(existing == manifest.as_bytes()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        });
        let cleanup = remove_staging(&temporary);
        published?;
        cleanup?;
        sync_directory(&pins)?;
        sync_directory(&self.root)?;
        Ok(())
    }

    fn verified_closure(&self, root: &Digest) -> Result<BTreeSet<(String, i64)>> {
        let mut pending = vec![(root.clone(), true)];
        let mut seen = BTreeSet::new();
        while let Some((digest, is_directory)) = pending.pop() {
            // A digest reached both as a file and as a directory must still
            // be decoded as a directory so its subtree is verified.
            if !seen.insert((digest.hash.clone(), digest.size_bytes, is_directory)) {
                continue;
            }
            let bytes = self.read(&digest)?;
            if is_directory {
                let directory = Directory::decode(bytes.as_slice())?;
                for file in directory.files {
                    pending.push((file.digest.try_into()?, false));
                }
                for directory in directory.directories {
                    pending.push((directory.digest.try_into()?, true));
                }
            }
        }
        Ok(seen
            .into_iter()
            .map(|(hash, size, _)| (hash, size))
            .collect())
    }
}

fn store_lock(path: &Path) -> Result<Arc<Mutex<()>>> {
    let locks = STORE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks
        .lock()
        .map_err(|_| anyhow::anyhow!("store lock registry poisoned"))?;
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    Ok(lock)
}

/// Serializes publishers and collectors across processes sharing the store.
/// The lock file is persistent because unlinking a held flock would split the
/// lock domain between processes that already opened it and later openers.
#[cfg(unix)]
fn lock_store_processes(root: &Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let path = root.join(".store.lock");
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).mode(0o600);
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = options.open(path)?;
    ensure!(
        file.metadata()?.file_type().is_file(),
        "store lock is not a regular file"
    );
    // SAFETY: `file` owns a valid descriptor, and flock does not retain the
    // pointer. The lock is released when the returned file is dropped.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(file)
}

#[cfg(not(unix))]
fn lock_store_processes(_root: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Digest, ObjectStore};
    #[cfg(unix)]
    use super::{
        inject_directory_sync_failure, inject_directory_sync_permission_denied,
        inject_object_read_failure, lock_store_processes,
    };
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
        inject_directory_sync_failure(parent.path(), 1);
        assert!(ObjectStore::open(&root).is_err());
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
        inject_directory_sync_failure(parent.path(), 1);
        assert!(store.put(b"durable object").is_err());
        assert_eq!(store.put(b"durable object").unwrap(), digest);
    }

    #[cfg(unix)]
    #[test]
    fn nested_open_retry_syncs_ancestor_boundary() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("a/b/store");
        let ancestor = parent.path().join("a");
        inject_directory_sync_failure(&ancestor, 1);
        assert!(ObjectStore::open(&root).is_err());
        inject_directory_sync_failure(&ancestor, 1);
        assert!(ObjectStore::open(&root).is_err());
        assert!(ObjectStore::open(&root).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn open_accepts_symlinked_parent() {
        let parent = tempfile::tempdir().unwrap();
        let real = parent.path().join("real");
        fs::create_dir(&real).unwrap();
        let alias = parent.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert!(ObjectStore::open(alias.join("store")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn open_rejects_symlink_root_with_trailing_separator() {
        let parent = tempfile::tempdir().unwrap();
        let target = parent.path().join("target");
        fs::create_dir(&target).unwrap();
        let alias = parent.path().join("store");
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let with_separator = format!("{}/", alias.display());
        assert!(ObjectStore::open(with_separator).is_err());
        let real = parent.path().join("real-store");
        let real_with_separator = format!("{}/", real.display());
        assert!(ObjectStore::open(real_with_separator).is_ok());
    }

    #[test]
    fn pin_rejects_invalid_closures_and_collect_preserves_pin() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let file = store.put(b"file").unwrap();
        let nested_bytes = super::encode_directory(vec![(
            "file".into(),
            super::Entry::File {
                digest: file.clone(),
                executable: false,
            },
        )])
        .unwrap();
        let nested = store.put(&nested_bytes).unwrap();
        let root_bytes = super::encode_directory(vec![(
            "nested".into(),
            super::Entry::Directory(nested.clone()),
        )])
        .unwrap();
        let root = store.put(&root_bytes).unwrap();
        let closure = vec![root.clone(), nested.clone(), file.clone()];

        assert!(
            store
                .pin(
                    &root,
                    &[root.clone(), nested.clone(), file.clone(), file.clone()]
                )
                .is_err()
        );
        assert!(store.pin(&root, &[root.clone(), nested.clone()]).is_err());
        let assert_extra = Digest::of(b"extra");
        assert!(
            store
                .pin(
                    &root,
                    &[root.clone(), nested.clone(), file.clone(), assert_extra]
                )
                .is_err()
        );
        let false_size = Digest::try_from(super::WireDigest {
            hash: file.hash().to_owned(),
            size_bytes: file.size_bytes() + 1,
        })
        .unwrap();
        assert!(
            store
                .pin(&root, &[root.clone(), nested.clone(), false_size])
                .is_err()
        );
        store.pin(&root, &closure).unwrap();
        let extra = store.put(b"collect me").unwrap();
        assert_eq!(store.collect_garbage(&[], &[]).unwrap(), 1);
        assert!(store.read(&root).is_ok());
        assert!(store.read(&nested).is_ok());
        assert!(store.read(&file).is_ok());
        assert!(store.read(&extra).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn pin_retry_syncs_published_pin_before_success() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let root = store.put(&[]).unwrap();
        inject_directory_sync_failure(&parent.path().join("pins"), 1);
        assert!(store.pin(&root, std::slice::from_ref(&root)).is_err());
        assert!(parent.path().join("pins").join(root.hash()).is_file());
        inject_directory_sync_failure(&parent.path().join("pins"), 1);
        assert!(store.pin(&root, std::slice::from_ref(&root)).is_err());
        assert!(store.pin(&root, std::slice::from_ref(&root)).is_ok());
    }

    #[test]
    fn pin_write_failure_leaves_no_partial_manifest() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let file = store.put(b"pinned file").unwrap();
        let root_bytes = super::encode_directory(vec![(
            "file".into(),
            super::Entry::File {
                digest: file.clone(),
                executable: false,
            },
        )])
        .unwrap();
        let root = store.put(&root_bytes).unwrap();
        let closure = [root.clone(), file.clone()];

        let pin_path = parent.path().join("pins").join(root.hash());
        let crashed = store.pin_with_writer(&root, &closure, |file, bytes| {
            file.write_all(&bytes[..bytes.len() / 2])?;
            assert!(!pin_path.exists());
            Err(std::io::Error::other("simulated crash mid-write"))
        });
        assert!(crashed.is_err());
        assert!(!pin_path.exists());

        assert_eq!(
            store
                .collect_garbage(std::slice::from_ref(&root), &[])
                .unwrap(),
            0
        );
        store.pin(&root, &closure).unwrap();
        assert_eq!(store.collect_garbage(&[], &[]).unwrap(), 0);
        assert!(store.read(&file).is_ok());
    }

    #[test]
    fn pin_repairs_truncated_manifest() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let file = store.put(b"pinned file").unwrap();
        let root_bytes = super::encode_directory(vec![(
            "file".into(),
            super::Entry::File {
                digest: file.clone(),
                executable: false,
            },
        )])
        .unwrap();
        let root = store.put(&root_bytes).unwrap();
        let pins = parent.path().join("pins");
        fs::create_dir_all(&pins).unwrap();
        // A manifest left truncated by a crashed non-atomic writer.
        fs::write(pins.join(root.hash()), &file.hash()[..10]).unwrap();
        assert!(store.collect_garbage(&[], &[]).is_err());

        store.pin(&root, &[root.clone(), file.clone()]).unwrap();
        assert_eq!(store.collect_garbage(&[], &[]).unwrap(), 0);
        assert!(store.read(&file).is_ok());
        assert!(store.read(&root).is_ok());
    }

    #[test]
    fn gc_keeps_closure_of_referenced_root() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let child = store.put(b"child").unwrap();
        let deep = store.put(b"deep").unwrap();
        let sub_bytes = super::encode_directory(vec![(
            "deep".into(),
            super::Entry::File {
                digest: deep.clone(),
                executable: false,
            },
        )])
        .unwrap();
        let sub = store.put(&sub_bytes).unwrap();
        let root_bytes = super::encode_directory(vec![
            (
                "child".into(),
                super::Entry::File {
                    digest: child.clone(),
                    executable: false,
                },
            ),
            ("sub".into(), super::Entry::Directory(sub.clone())),
        ])
        .unwrap();
        let root = store.put(&root_bytes).unwrap();
        let garbage = store.put(b"garbage").unwrap();
        assert_eq!(
            store
                .collect_garbage(std::slice::from_ref(&root), &[])
                .unwrap(),
            1
        );
        for kept in [&root, &child, &sub, &deep] {
            assert!(store.read(kept).is_ok());
        }
        assert!(store.read(&garbage).is_err());
    }

    #[test]
    fn gc_refuses_root_with_missing_child() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let root_bytes = super::encode_directory(vec![(
            "gone".into(),
            super::Entry::File {
                digest: Digest::of(b"never stored"),
                executable: false,
            },
        )])
        .unwrap();
        let root = store.put(&root_bytes).unwrap();
        let unrelated = store.put(b"unrelated").unwrap();
        assert!(store.collect_garbage(&[root], &[]).is_err());
        assert!(store.read(&unrelated).is_ok());
    }

    #[test]
    fn pin_verifies_digest_reached_as_file_and_directory() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let missing = Digest::of(b"never stored");
        // `dual` is valid as file bytes and also decodes as a directory whose
        // child is absent from the store.
        let dual_bytes = super::encode_directory(vec![(
            "missing".into(),
            super::Entry::File {
                digest: missing.clone(),
                executable: false,
            },
        )])
        .unwrap();
        let dual = store.put(&dual_bytes).unwrap();
        let holder_bytes = super::encode_directory(vec![(
            "dual".into(),
            super::Entry::File {
                digest: dual.clone(),
                executable: false,
            },
        )])
        .unwrap();
        let holder = store.put(&holder_bytes).unwrap();
        // Traversal pops `b` first, so `dual` is first reached as a file and
        // only afterwards as the directory `a`.
        let root_bytes = super::encode_directory(vec![
            ("a".into(), super::Entry::Directory(dual.clone())),
            ("b".into(), super::Entry::Directory(holder.clone())),
        ])
        .unwrap();
        let root = store.put(&root_bytes).unwrap();

        assert!(
            store
                .pin(&root, &[root.clone(), holder.clone(), dual.clone()])
                .is_err()
        );
        assert!(!parent.path().join("pins").join(root.hash()).exists());

        store.put(b"never stored").unwrap();
        store
            .pin(&root, &[root.clone(), holder, dual, missing])
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn open_tolerates_unreadable_ancestor_directory() {
        let parent = tempfile::tempdir().unwrap();
        let ancestor = parent.path().join("traverse-only");
        let root = ancestor.join("store");
        fs::create_dir_all(&root).unwrap();
        // Models a 0711 ancestor: traversable but O_RDONLY fails with EACCES.
        inject_directory_sync_permission_denied(&ancestor);
        assert!(ObjectStore::open(&root).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn open_still_rejects_unreadable_store_root() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("store");
        fs::create_dir_all(&root).unwrap();
        inject_directory_sync_permission_denied(&root);
        assert!(ObjectStore::open(&root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn gc_waits_for_active_writer_even_when_staging_pid_is_ambiguous() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let parent = tempfile::tempdir().unwrap();
        let _store = ObjectStore::open(parent.path()).unwrap();
        let staging = parent.path().join(format!(".tmp-{}-0", std::process::id()));
        fs::write(&staging, b"writer still active").unwrap();
        // Model a writer in another PID namespace whose reported PID happens
        // to equal this collector's PID. Its shared store lock proves liveness.
        let writer_lock = lock_store_processes(parent.path()).unwrap();
        let collector = ObjectStore {
            root: parent.path().to_path_buf(),
            lock: Arc::new(Mutex::new(())),
        };
        let (started_tx, started_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let removed = collector.collect_garbage(&[], &[]).unwrap();
            finished_tx.send(removed).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(finished_rx.recv_timeout(Duration::from_millis(25)).is_err());
        assert!(staging.exists(), "active writer staging file stays linked");
        drop(writer_lock);
        assert_eq!(finished_rx.recv().unwrap(), 0);
        thread.join().unwrap();
        assert!(
            !staging.exists(),
            "staging file is swept after writer exits"
        );
    }

    #[cfg(unix)]
    #[test]
    fn put_preserves_permission_errors_reading_existing_objects() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let digest = store.put(b"original bytes").unwrap();
        let path = parent.path().join(digest.hash());
        fs::write(&path, b"corrupt bytes").unwrap();
        inject_object_read_failure(&path, std::io::ErrorKind::PermissionDenied);

        assert!(store.put(b"original bytes").is_err());
        assert_eq!(fs::read(path).unwrap(), b"corrupt bytes");
    }

    #[cfg(unix)]
    #[test]
    fn put_preserves_permission_errors_after_publication_race() {
        let parent = tempfile::tempdir().unwrap();
        let store = ObjectStore::open(parent.path()).unwrap();
        let bytes = b"new object";
        let digest = Digest::of(bytes);
        let path = parent.path().join(digest.hash());
        let result = store.put_with_writer(bytes, |file, bytes| {
            file.write_all(bytes)?;
            fs::write(&path, b"corrupt winner")?;
            inject_object_read_failure(&path, std::io::ErrorKind::PermissionDenied);
            Ok(())
        });

        assert!(result.is_err());
        assert_eq!(fs::read(path).unwrap(), b"corrupt winner");
    }

    #[cfg(not(unix))]
    #[test]
    fn open_reports_unsupported_durability_without_directory_sync() {
        let parent = tempfile::tempdir().unwrap();
        assert!(ObjectStore::open(parent.path().join("store")).is_err());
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

const STAGING_PREFIX: &str = ".tmp-";

fn remove_staging(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn is_permission_denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Whether `name` has the `.tmp-<pid>-<serial>` staging-file shape.
fn is_staging_name(name: &str) -> bool {
    let Some((pid, serial)) = name
        .strip_prefix(STAGING_PREFIX)
        .and_then(|rest| rest.split_once('-'))
    else {
        return false;
    };
    if serial.is_empty() || !serial.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit())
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
    ensure!(
        directory.metadata()?.is_dir(),
        "sync target is not a directory"
    );
    directory.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "durable object storage requires directory sync support",
    )
    .into())
}

#[cfg(all(test, unix))]
thread_local! {
    static FAIL_DIRECTORY_SYNC: std::cell::RefCell<Option<(PathBuf, usize, Option<std::io::ErrorKind>)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
fn inject_directory_sync_failure(path: &Path, occurrence: usize) {
    FAIL_DIRECTORY_SYNC
        .with(|fault| *fault.borrow_mut() = Some((path.to_owned(), occurrence, None)));
}

#[cfg(all(test, unix))]
fn inject_directory_sync_permission_denied(path: &Path) {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    FAIL_DIRECTORY_SYNC.with(|fault| {
        *fault.borrow_mut() = Some((path, 1, Some(std::io::ErrorKind::PermissionDenied)));
    });
}

#[cfg(test)]
thread_local! {
    static FAIL_OBJECT_READ: std::cell::RefCell<Option<(PathBuf, std::io::ErrorKind)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn inject_object_read_failure(path: &Path, kind: std::io::ErrorKind) {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    FAIL_OBJECT_READ.with(|fault| *fault.borrow_mut() = Some((path, kind)));
}

#[cfg(test)]
fn injected_object_read_failure(path: &Path) -> Result<()> {
    FAIL_OBJECT_READ.with(|fault| {
        let mut fault = fault.borrow_mut();
        if fault.as_ref().is_some_and(|(target, _)| target == path) {
            let (_, kind) = fault.take().expect("matched test fault remains present");
            return Err(std::io::Error::new(kind, "injected object read failure").into());
        }
        Ok(())
    })
}

#[cfg(all(test, unix))]
fn injected_sync_failure(path: &Path) -> Result<()> {
    use anyhow::bail;
    FAIL_DIRECTORY_SYNC.with(|fault| {
        let mut fault = fault.borrow_mut();
        let Some((target, remaining, kind)) = fault.as_mut() else {
            return Ok(());
        };
        if target != path {
            return Ok(());
        }
        if *remaining > 1 {
            *remaining -= 1;
            return Ok(());
        }
        let kind = *kind;
        *fault = None;
        if let Some(kind) = kind {
            return Err(std::io::Error::new(kind, "injected directory sync failure").into());
        }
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
