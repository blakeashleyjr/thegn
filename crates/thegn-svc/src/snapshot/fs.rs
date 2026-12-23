//! Host-local filesystem snapshot store — the zero-config default. Layout:
//! `<root>/<repo>/<worktree>/<env>/<snapshot-id>/{manifest.json,bundle,patch,tar}`
//! with `<root>` = `[lifecycle.snapshot] dir` or
//! `$XDG_STATE_HOME/thegn/snapshots`. A relative `dir` resolves against
//! `$XDG_STATE_HOME/thegn`, never the process working directory, so the host
//! and a CLI restore started elsewhere agree on one root.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use thegn_core::config_env_tables::SnapshotStoreConfig;
use thegn_core::snapshot_meta::{SnapshotKey, SnapshotManifest};

use super::{SnapshotAlreadyExists, SnapshotStore};

const MAX_SNAPSHOT_FILE_BYTES: u64 = 1024 * 1024 * 1024;

pub struct FsSnapshotStore {
    root: PathBuf,
}

impl FsSnapshotStore {
    pub fn new(cfg: &SnapshotStoreConfig) -> Result<Self> {
        let state_home = thegn_core::util::xdg_state_home();
        let fallback_home = thegn_core::util::home();
        Ok(FsSnapshotStore {
            root: resolve_configured_root(&cfg.dir, &state_home, &fallback_home)
                .context("resolve local snapshot store root")?,
        })
    }

    /// Root for one snapshot id. `id` and artifact names come from manifests
    /// we wrote, but stay defensive: reject anything path-shaped.
    fn snap_dir(&self, key: &SnapshotKey, id: &str) -> Result<PathBuf> {
        check_component(id)?;
        Ok(self.root.join(key.prefix()).join(id))
    }

    fn prepare_dir(&self, dir: &Path) -> Result<()> {
        // Do not chmod ancestors such as /tmp or /home. Validate the configured
        // root, then each store-owned component below it independently.
        self.prepare_root()?;
        let relative = dir
            .strip_prefix(&self.root)
            .context("snapshot path escaped store root")?;
        let mut current = self.root.clone();
        for component in relative.components() {
            current.push(component.as_os_str());
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    anyhow::bail!(
                        "refusing non-directory snapshot component {}",
                        current.display()
                    );
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match fs::create_dir(&current) {
                        Ok(()) => sync_directory(current.parent().unwrap_or(&self.root))?,
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("create {}", current.display()));
                        }
                    }
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("stat {}", current.display()));
                }
            }
            thegn_core::fsperm::ensure_private_dir(&current).with_context(|| {
                format!("prepare private snapshot directory {}", current.display())
            })?;
        }
        Ok(())
    }

    fn prepare_root(&self) -> Result<()> {
        let root = if self.root.is_absolute() {
            self.root.clone()
        } else {
            std::env::current_dir()?.join(&self.root)
        };
        let mut current = PathBuf::from(std::path::MAIN_SEPARATOR.to_string());
        for component in root.components().skip(1) {
            current.push(component.as_os_str());
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    anyhow::bail!(
                        "refusing non-directory snapshot root component {}",
                        current.display()
                    );
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&current).with_context(|| {
                        format!("create snapshot root component {}", current.display())
                    })?;
                    if let Some(parent) = current.parent() {
                        sync_directory(parent)?;
                    }
                    sync_directory(&current)?;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("stat {}", current.display()));
                }
            }
        }
        thegn_core::fsperm::ensure_private_dir(&root)
            .with_context(|| format!("prepare private snapshot root {}", root.display()))?;
        sync_directory(&root)?;
        Ok(())
    }

    fn check_existing_dir(&self, dir: &Path) -> Result<()> {
        let relative = dir
            .strip_prefix(&self.root)
            .context("snapshot path escaped store root")?;
        let mut current = self.root.clone();
        let mut components = relative.components();
        let meta = fs::symlink_metadata(&current)
            .with_context(|| format!("stat snapshot directory {}", current.display()))?;
        check_private_directory(&current, &meta)?;
        for component in &mut components {
            current.push(component.as_os_str());
            let meta = fs::symlink_metadata(&current)
                .with_context(|| format!("stat snapshot directory {}", current.display()))?;
            check_private_directory(&current, &meta)?;
        }
        Ok(())
    }

    /// Publish one snapshot object create-only: an existing destination is
    /// refused and never replaced. Filesystems without hard-link support fail
    /// closed.
    fn write_atomic(&self, dir: &Path, name: &str, data: &[u8]) -> Result<()> {
        check_component(name)?;
        check_size(data.len() as u64)?;
        self.prepare_dir(dir)?;
        let dst = dir.join(name);
        match fs::symlink_metadata(&dst) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                anyhow::bail!(
                    "refusing non-regular snapshot destination {}",
                    dst.display()
                );
            }
            Ok(_) => return Err(already_exists(&dst)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("stat {}", dst.display())),
        }

        let (tmp, mut file) = create_staging_file(dir, name)?;
        let result = (|| -> Result<()> {
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            match fs::hard_link(&tmp, &dst) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(already_exists(&dst))
                }
                Err(error) => Err(error.into()),
            }
        })();
        if let Err(error) = result {
            let publish_error = error.context(format!("publish {}", dst.display()));
            return match fs::remove_file(&tmp) {
                Ok(()) => Err(publish_error),
                Err(cleanup_error) if cleanup_error.kind() == std::io::ErrorKind::NotFound => {
                    Err(publish_error)
                }
                Err(cleanup_error) => Err(publish_error.context(format!(
                    "also failed to remove staging file {}: {cleanup_error}",
                    tmp.display()
                ))),
            };
        }
        match fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "publish {}: remove staging file {}",
                        dst.display(),
                        tmp.display()
                    )
                });
            }
        }
        sync_directory(dir).with_context(|| format!("publish {}", dst.display()))?;
        Ok(())
    }

    fn read_file(path: &Path) -> Result<Vec<u8>> {
        let mut file = thegn_core::fsperm::open_regular_file_nofollow(path)
            .with_context(|| format!("open snapshot file {}", path.display()))?;
        check_private_file(&file, path, true)?;
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(MAX_SNAPSHOT_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read snapshot file {}", path.display()))?;
        if bytes.len() as u64 > MAX_SNAPSHOT_FILE_BYTES {
            anyhow::bail!(
                "snapshot file {} exceeds the {} byte limit",
                path.display(),
                MAX_SNAPSHOT_FILE_BYTES
            );
        }
        Ok(bytes)
    }
}

/// Use an absolute XDG state home, falling back to the home directory when
/// the environment value is malformed.
fn resolve_state_dir(state_home: &Path, fallback_home: &Path) -> Result<PathBuf> {
    if state_home.is_absolute() {
        return Ok(state_home.to_path_buf());
    }
    if fallback_home.is_absolute() {
        return Ok(fallback_home.join(".local/state"));
    }
    anyhow::bail!(
        "XDG_STATE_HOME must be absolute and the home directory fallback is not absolute"
    )
}

/// Resolve an explicit absolute override without consulting XDG state. All
/// other roots use a validated absolute state home before joining `thegn`.
fn resolve_configured_root(dir: &str, state_home: &Path, fallback_home: &Path) -> Result<PathBuf> {
    let dir = dir.trim();
    if Path::new(dir).is_absolute() {
        return Ok(PathBuf::from(dir));
    }
    let state_dir = resolve_state_dir(state_home, fallback_home)?.join("thegn");
    resolve_root(dir, &state_dir)
}

/// The store root: empty ⇒ `<state_dir>/snapshots`; a relative `dir` is
/// anchored at the absolute state directory so the result never depends on cwd.
fn resolve_root(dir: &str, state_dir: &Path) -> Result<PathBuf> {
    let dir = dir.trim();
    if dir.is_empty() {
        Ok(state_dir.join("snapshots"))
    } else {
        // `join` keeps an absolute `dir` as is.
        if Path::new(dir).is_absolute() {
            Ok(PathBuf::from(dir))
        } else if state_dir.is_absolute() {
            Ok(state_dir.join(dir))
        } else {
            anyhow::bail!("snapshot state directory must be absolute to resolve relative dir")
        }
    }
}

/// Create-only conflict, typed so callers can tell a generation collision
/// from a retryable failure (see [`SnapshotAlreadyExists`]).
fn already_exists(dst: &Path) -> anyhow::Error {
    anyhow::Error::new(SnapshotAlreadyExists {
        object: dst.display().to_string(),
    })
    .context("refusing to overwrite a published snapshot")
}

fn create_staging_file(dir: &Path, name: &str) -> Result<(PathBuf, File)> {
    for _ in 0..16 {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).context("generate snapshot staging name")?;
        let suffix = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let path = dir.join(format!(".tmp-{name}-{suffix}"));
        match thegn_core::fsperm::create_owner_only_exclusive(&path) {
            Ok(file) => {
                let meta = file.metadata().context("stat open snapshot staging file")?;
                if !meta.file_type().is_file() {
                    anyhow::bail!("snapshot staging file is not a private regular file");
                }
                if !thegn_core::fsperm::owned_by_current_user(&meta) {
                    anyhow::bail!("snapshot staging file is owned by another user");
                }
                check_private_file(&file, &path, false)?;
                return Ok((path, file));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("create staging file {}", path.display()));
            }
        }
    }
    anyhow::bail!("could not allocate a unique snapshot staging file for {name:?}")
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

fn check_private_directory(path: &Path, meta: &fs::Metadata) -> Result<()> {
    if meta.file_type().is_symlink() || !meta.is_dir() {
        anyhow::bail!(
            "refusing non-directory snapshot component {}",
            path.display()
        );
    }
    if !thegn_core::fsperm::owned_by_current_user(meta) {
        anyhow::bail!(
            "snapshot directory {} is owned by another user",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o022 != 0 {
            anyhow::bail!(
                "snapshot directory {} is group- or world-writable",
                path.display()
            );
        }
    }
    #[cfg(not(unix))]
    if thegn_core::fsperm::mode_bits(path)?.is_some_and(|mode| mode & 0o022 != 0) {
        anyhow::bail!(
            "snapshot directory {} is group- or world-writable",
            path.display()
        );
    }
    Ok(())
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn check_private_file(file: &File, path: &Path, allow_staging_alias: bool) -> Result<()> {
    let metadata = file
        .metadata()
        .with_context(|| format!("stat opened snapshot file {}", path.display()))?;
    if !metadata.is_file() || !thegn_core::fsperm::owned_by_current_user(&metadata) {
        anyhow::bail!(
            "snapshot file {} is not an owner-owned regular file",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        /// `write_atomic` publishes by hard-linking its staging file to the
        /// final name and then unlinking the staging name, so a published
        /// object has two links for that instant, and keeps both forever if
        /// the process dies in between. Accept exactly that alias: a sibling
        /// named `.tmp-<name>-<32 lowercase hex digits>` in the same directory
        /// with the same device, inode, and link count of two, or a second
        /// link that is already gone when we look again.
        fn is_staging_alias(file: &File, metadata: &fs::Metadata, path: &Path) -> Result<bool> {
            if metadata.nlink() != 2 {
                return Ok(false);
            }
            let (Some(dir), Some(name)) = (
                path.parent(),
                path.file_name().and_then(|name| name.to_str()),
            ) else {
                return Ok(false);
            };
            fn is_staging_suffix(suffix: &str) -> bool {
                suffix.len() == 32
                    && suffix
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            }
            let staging_prefix = format!(".tmp-{name}-");
            let entries = fs::read_dir(dir)
                .with_context(|| format!("list snapshot directory {}", dir.display()))?;
            for entry in entries {
                let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
                if !entry.file_name().to_str().is_some_and(|sibling| {
                    sibling
                        .strip_prefix(staging_prefix.as_str())
                        .is_some_and(is_staging_suffix)
                }) {
                    continue;
                }
                match fs::symlink_metadata(entry.path()) {
                    Ok(sibling)
                        if sibling.file_type().is_file()
                            && sibling.dev() == metadata.dev()
                            && sibling.ino() == metadata.ino()
                            && sibling.nlink() == 2 =>
                    {
                        return Ok(true);
                    }
                    Ok(_) => {}
                    // The publisher unlinked it after read_dir saw it.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("stat {}", entry.path().display()));
                    }
                }
            }
            let now = file
                .metadata()
                .with_context(|| format!("stat opened snapshot file {}", path.display()))?;
            Ok(now.nlink() == 1)
        }

        if metadata.mode() & 0o077 != 0
            || (metadata.nlink() != 1
                && !(allow_staging_alias && is_staging_alias(file, &metadata, path)?))
        {
            anyhow::bail!(
                "snapshot file {} is not private or has multiple links",
                path.display()
            );
        }
    }
    Ok(())
}

fn check_size(len: u64) -> Result<()> {
    if len > MAX_SNAPSHOT_FILE_BYTES {
        anyhow::bail!(
            "snapshot file exceeds the {} byte limit",
            MAX_SNAPSHOT_FILE_BYTES
        );
    }
    Ok(())
}

/// Reject ids/names that could escape the snapshot directory.
fn check_component(s: &str) -> Result<()> {
    if s.is_empty() || s.contains(['/', '\\']) || s == "." || s == ".." {
        anyhow::bail!("invalid snapshot path component {s:?}");
    }
    Ok(())
}

impl SnapshotStore for FsSnapshotStore {
    fn put(&self, key: &SnapshotKey, id: &str, name: &str, data: &[u8]) -> Result<()> {
        check_component(name)?;
        self.write_atomic(&self.snap_dir(key, id)?, name, data)
    }

    fn get(&self, key: &SnapshotKey, id: &str, name: &str) -> Result<Vec<u8>> {
        check_component(name)?;
        let dir = self.snap_dir(key, id)?;
        self.check_existing_dir(&dir)?;
        let p = dir.join(name);
        Self::read_file(&p)
    }

    fn put_manifest(&self, key: &SnapshotKey, manifest: &SnapshotManifest) -> Result<()> {
        let data = serde_json::to_vec_pretty(manifest)?;
        self.write_atomic(&self.snap_dir(key, &manifest.id)?, "manifest.json", &data)
    }

    fn get_manifest(&self, key: &SnapshotKey, id: &str) -> Result<SnapshotManifest> {
        let dir = self.snap_dir(key, id)?;
        self.check_existing_dir(&dir)?;
        let p = dir.join("manifest.json");
        let data = Self::read_file(&p)?;
        let manifest: SnapshotManifest = serde_json::from_slice(&data)?;
        if manifest.id != id {
            anyhow::bail!(
                "snapshot manifest id {:?} does not match directory id {id:?}",
                manifest.id
            );
        }
        Ok(manifest)
    }

    fn list(&self, key: &SnapshotKey) -> Result<Vec<SnapshotManifest>> {
        let dir = self.root.join(key.prefix());
        let mut out = Vec::new();
        match self.check_existing_dir(&dir) {
            Ok(()) => {}
            Err(error)
                if error
                    .root_cause()
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io_error| io_error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(out);
            }
            Err(error) => return Err(error),
        }
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
            let meta = match fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                // Pruned by a concurrent delete after read_dir saw it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("stat {}", entry.path().display()));
                }
            };
            if meta.file_type().is_symlink() {
                // A symlink could redirect restore outside the private root.
                anyhow::bail!(
                    "refusing symlinked snapshot entry {}",
                    entry.path().display()
                );
            }
            if !meta.is_dir() {
                // Stray files (.DS_Store, editor backups) are not snapshots;
                // they must not block restore or retention for the worktree.
                tracing::warn!(
                    target: "thegn::lifecycle",
                    path = %entry.path().display(),
                    "skipping non-directory entry in snapshot prefix"
                );
                continue;
            }
            // Snapshot ids are UTF-8 path components we wrote ourselves; any
            // other directory is a stray and, like a stray file, must not
            // block restore or retention for the worktree.
            let Some(id) = entry
                .file_name()
                .into_string()
                .ok()
                .filter(|id| check_component(id).is_ok())
            else {
                tracing::warn!(
                    target: "thegn::lifecycle",
                    path = %entry.path().display(),
                    "skipping directory with an invalid snapshot id in snapshot prefix"
                );
                continue;
            };
            match self.get_manifest(key, &id) {
                Ok(manifest) => out.push(manifest),
                Err(error)
                    if error
                        .root_cause()
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io_error| {
                            io_error.kind() == std::io::ErrorKind::NotFound
                        }) => {}
                Err(error) => return Err(error),
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    fn delete(&self, key: &SnapshotKey, id: &str) -> Result<()> {
        let dir = self.snap_dir(key, id)?;
        if let Err(error) = self.check_existing_dir(dir.parent().unwrap_or(&self.root)) {
            if error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_error| io_error.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(());
            }
            return Err(error);
        }
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                anyhow::bail!("refusing non-directory snapshot path {}", dir.display());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("stat {}", dir.display())),
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            // A concurrent delete removed it after the stat above.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("delete {}", dir.display())),
        }
        sync_directory(dir.parent().unwrap_or(&self.root))
            .context("sync snapshot directory after delete")
    }
}

#[cfg(test)]
mod tests {
    use thegn_core::snapshot_meta::{ArtifactMeta, SnapshotManifest};

    use super::*;

    fn store(root: &Path) -> FsSnapshotStore {
        FsSnapshotStore {
            root: root.to_path_buf(),
        }
    }

    fn key() -> SnapshotKey {
        SnapshotKey {
            repo_slug: "repo".into(),
            worktree_slug: "wt".into(),
            env: "hetzner".into(),
        }
    }

    fn manifest(t: i64) -> SnapshotManifest {
        SnapshotManifest::new(
            Some("abcd1234"),
            "main",
            t,
            vec![ArtifactMeta {
                name: "bundle".into(),
                bytes: 4,
                sha256: "e".repeat(64),
            }],
        )
    }

    #[test]
    fn roundtrip_artifacts_and_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        let m = manifest(10);
        s.put(&k, &m.id, "bundle", b"data").unwrap();
        s.put_manifest(&k, &m).unwrap();
        assert_eq!(s.get(&k, &m.id, "bundle").unwrap(), b"data");
        assert_eq!(s.get_manifest(&k, &m.id).unwrap(), m);
        let all = s.list(&k).unwrap();
        assert_eq!(all, vec![m]);
    }

    #[test]
    fn republishing_a_manifest_is_refused_and_keeps_the_published_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        let m = manifest(10);
        s.put_manifest(&k, &m).unwrap();
        let other = SnapshotManifest {
            branch: "other".into(),
            ..m.clone()
        };

        let error = s.put_manifest(&k, &other).unwrap_err();

        assert!(format!("{error:#}").contains("already exists"));
        assert_eq!(s.get_manifest(&k, &m.id).unwrap(), m);
    }

    #[test]
    fn republishing_an_artifact_is_refused_and_keeps_the_published_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        s.put(&k, "gen-1", "bundle", b"data").unwrap();

        let error = s.put(&k, "gen-1", "bundle", b"evil").unwrap_err();

        assert!(format!("{error:#}").contains("already exists"));
        assert_eq!(s.get(&k, "gen-1", "bundle").unwrap(), b"data");
    }

    #[test]
    fn concurrent_publishers_of_one_object_have_exactly_one_winner() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();

        // All scoped threads race from an initially absent destination;
        // hard_link lets one publisher win and refuses every later link.
        let barrier = std::sync::Barrier::new(8);
        let outcomes = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|n| {
                    let s = &s;
                    let k = &k;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let bytes = format!("writer-{n}");
                        barrier.wait();
                        (bytes.clone(), s.put(k, "gen-1", "bundle", bytes.as_bytes()))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });

        let winners: Vec<&str> = outcomes
            .iter()
            .filter_map(|(bytes, result)| result.is_ok().then_some(bytes.as_str()))
            .collect();
        assert_eq!(winners.len(), 1);
        assert_eq!(s.get(&k, "gen-1", "bundle").unwrap(), winners[0].as_bytes());

        let dir = s.snap_dir(&k, "gen-1").unwrap();
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["bundle"]);
    }

    #[test]
    fn artifact_publish_leaves_no_staging_files() {
        // Positive control: this also passes against the pre-change publisher.
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        s.put(&k, "gen-1", "bundle", b"data").unwrap();

        let dir = s.snap_dir(&k, "gen-1").unwrap();
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["bundle"]);
    }

    #[test]
    fn torn_write_without_manifest_is_invisible() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        s.put(&k, "00000000000000000005-dead", "bundle", b"x")
            .unwrap();
        assert!(s.list(&k).unwrap().is_empty());
        let m = manifest(6);
        s.put_manifest(&k, &m).unwrap();
        let dir = tmp.path().join(k.prefix()).join(&m.id);
        let names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["manifest.json"]);
    }

    #[test]
    fn list_sorts_oldest_first_and_delete_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        let (a, b) = (manifest(2), manifest(1));
        s.put_manifest(&k, &a).unwrap();
        s.put_manifest(&k, &b).unwrap();
        let ids: Vec<String> = s.list(&k).unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![b.id.clone(), a.id.clone()]);
        s.delete(&k, &b.id).unwrap();
        s.delete(&k, &b.id).unwrap();
        assert_eq!(s.list(&k).unwrap().len(), 1);
        let other = SnapshotKey {
            repo_slug: "nope".into(),
            worktree_slug: "x".into(),
            env: "y".into(),
        };
        assert!(s.list(&other).unwrap().is_empty());
    }

    #[test]
    fn configured_absolute_dir_is_kept_verbatim() {
        // Relative and `~` dirs are anchored at the state dir (see
        // `resolve_configured_root`); an absolute dir is used as is.
        let absolute = SnapshotStoreConfig {
            dir: "/srv/snaps".into(),
            ..SnapshotStoreConfig::default()
        };
        assert_eq!(
            FsSnapshotStore::new(&absolute).unwrap().root,
            PathBuf::from("/srv/snaps")
        );
    }

    #[test]
    fn concurrent_deletes_of_one_snapshot_all_succeed() {
        // `delete` documents that a missing snapshot is not an error because
        // retention pruning races with itself. Every racer must succeed.
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        for round in 0..300 {
            let id = format!("gen-{round}");
            for name in ["bundle", "patch", "tar", "manifest.json"] {
                s.put(&k, &id, name, b"data").unwrap();
            }
            let barrier = std::sync::Barrier::new(8);
            let failures = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..8)
                    .map(|_| {
                        let (s, k, id, barrier) = (&s, &k, &id, &barrier);
                        scope.spawn(move || {
                            barrier.wait();
                            s.delete(k, id).err().map(|error| format!("{error:#}"))
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .filter_map(|handle| handle.join().unwrap())
                    .collect::<Vec<_>>()
            });
            assert!(failures.is_empty(), "round {round}: {failures:?}");
            assert!(!s.snap_dir(&k, &id).unwrap().exists());
        }
    }

    #[test]
    fn list_concurrent_with_retention_delete_never_fails() {
        // Retention listing races with pruning; a snapshot that disappears
        // mid-listing is simply absent, never an error.
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        let keeper = manifest(1);
        s.put_manifest(&k, &keeper).unwrap();
        for round in 0..300 {
            let ids: Vec<String> = (0..16).map(|n| format!("gen-{round}-{n:02}")).collect();
            for id in &ids {
                s.put(&k, id, "bundle", b"data").unwrap();
            }
            let barrier = std::sync::Barrier::new(5);
            let failures = std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for chunk in ids.chunks(4) {
                    let (s, k, barrier) = (&s, &k, &barrier);
                    handles.push(scope.spawn(move || {
                        barrier.wait();
                        chunk
                            .iter()
                            .find_map(|id| s.delete(k, id).err())
                            .map(|error| format!("delete: {error:#}"))
                    }));
                }
                let (s, k, barrier) = (&s, &k, &barrier);
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    (0..4).find_map(|_| s.list(k).err().map(|e| format!("list: {e:#}")))
                }));
                handles
                    .into_iter()
                    .filter_map(|handle| handle.join().unwrap())
                    .collect::<Vec<_>>()
            });
            assert!(failures.is_empty(), "round {round}: {failures:?}");
        }
        assert_eq!(s.list(&k).unwrap(), vec![keeper]);
    }

    #[test]
    fn path_shaped_ids_and_names_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        assert!(s.put(&k, "../escape", "bundle", b"x").is_err());
        assert!(s.put(&k, "ok-id", "a/b", b"x").is_err());
        assert!(s.get(&k, "..", "bundle").is_err());
    }

    #[test]
    fn rejects_manifest_whose_id_does_not_match_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        let dir = s.snap_dir(&k, "directory-id").unwrap();
        s.prepare_dir(&dir).unwrap();
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec(&manifest(10)).unwrap(),
        )
        .unwrap();
        assert!(s.get_manifest(&k, "directory-id").is_err());
        assert!(s.list(&k).is_err());
    }

    #[test]
    fn create_only_conflicts_are_typed_snapshot_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        s.put(&k, "gen-1", "bundle", b"data").unwrap();
        let m = manifest(10);
        s.put_manifest(&k, &m).unwrap();

        let artifact = s.put(&k, "gen-1", "bundle", b"evil").unwrap_err();
        let manifest_error = s.put_manifest(&k, &m).unwrap_err();

        let artifact_conflict = artifact.downcast_ref::<SnapshotAlreadyExists>().unwrap();
        let expected_artifact = s
            .snap_dir(&k, "gen-1")
            .unwrap()
            .join("bundle")
            .display()
            .to_string();
        assert_eq!(artifact_conflict.object, expected_artifact);
        let manifest_conflict = manifest_error
            .downcast_ref::<SnapshotAlreadyExists>()
            .unwrap();
        let expected_manifest = s
            .snap_dir(&k, &m.id)
            .unwrap()
            .join("manifest.json")
            .display()
            .to_string();
        assert_eq!(manifest_conflict.object, expected_manifest);
    }

    #[test]
    fn relative_dir_resolves_against_absolute_state_dir_not_cwd() {
        let state = Path::new("/state/thegn");
        assert_eq!(resolve_root("", state).unwrap(), state.join("snapshots"));
        assert_eq!(resolve_root("  ", state).unwrap(), state.join("snapshots"));
        assert_eq!(resolve_root("snaps", state).unwrap(), state.join("snaps"));
        assert_eq!(
            resolve_root("/srv/thegn-snaps", state).unwrap(),
            PathBuf::from("/srv/thegn-snaps")
        );
        assert_eq!(
            resolve_state_dir(Path::new("state"), Path::new("/home/test")).unwrap(),
            Path::new("/home/test/.local/state")
        );
        assert!(resolve_state_dir(Path::new("state"), Path::new("home")).is_err());
        assert_eq!(
            resolve_configured_root("snaps", Path::new("state"), Path::new("/home/test"))
                .unwrap(),
            Path::new("/home/test/.local/state/thegn/snaps")
        );
        assert!(
            resolve_configured_root("snaps", Path::new("state"), Path::new("home")).is_err()
        );
        assert_eq!(
            resolve_configured_root("/srv/snaps", Path::new("state"), Path::new("home"))
                .unwrap(),
            Path::new("/srv/snaps")
        );
        let cfg = SnapshotStoreConfig {
            dir: "snaps".into(),
            ..SnapshotStoreConfig::default()
        };
        let root = FsSnapshotStore::new(&cfg).unwrap().root;
        assert_ne!(root, Path::new("snaps"));
        assert!(root.ends_with("thegn/snaps"));
    }

    #[test]
    fn list_skips_stray_non_directory_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let k = key();
        let m = manifest(10);
        s.put_manifest(&k, &m).unwrap();
        let prefix = tmp.path().join(k.prefix());
        fs::write(prefix.join(".DS_Store"), b"junk").unwrap();
        fs::write(prefix.join("notes.txt~"), b"junk").unwrap();

        assert_eq!(s.list(&k).unwrap(), vec![m]);
    }

    #[test]
    fn rejects_oversized_snapshot_data_before_writing() {
        assert!(check_size(MAX_SNAPSHOT_FILE_BYTES + 1).is_err());
        assert!(check_size(MAX_SNAPSHOT_FILE_BYTES).is_ok());
    }
}

#[cfg(test)]
#[path = "fs_tests.rs"]
mod fs_tests;
