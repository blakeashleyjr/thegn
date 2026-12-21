//! Bounded, versioned warm snapshots for view topics.
//!
//! File layout (`schema=2`): the line `schema=2`, a provenance line
//! `written_at_ms=<unix ms> origin_epoch=<writer's epoch>`, then the JSON body.
//! A `schema=1` file (body only, no provenance) still loads, with no time, so
//! an upgrade does not discard every warm copy.
//!
//! Writes are coalesced per topic with a **trailing edge**: the first change
//! writes at once, and any change inside the next [`COALESCE`] window is kept
//! (the newest wins) and written when the window closes, so the last change
//! before a quiet period is never lost.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use thegn_core::view::TopicId;
use tokio::time::Instant;

const SCHEMA_V1: &str = "schema=1\n";
const SCHEMA: &str = "schema=2\n";
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const COALESCE: Duration = Duration::from_secs(3);

/// What a persisted body says about where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Loaded {
    pub body: String,
    /// When it was written (Unix ms); `None` for a `schema=1` file.
    pub written_at_ms: Option<u64>,
    /// The writing daemon's epoch; `None` for a `schema=1` file.
    pub origin_epoch: Option<u64>,
}

/// Per-topic write coalescing state.
#[derive(Default)]
struct WriteState {
    /// When the last write was issued.
    last: Option<Instant>,
    /// The newest body that arrived inside the window, awaiting its edge.
    pending: Option<Arc<str>>,
    /// A task is sleeping until the window closes.
    armed: bool,
}

pub(super) struct SnapshotStore {
    dir: PathBuf,
    /// The daemon epoch stamped into every file this store writes.
    origin_epoch: u64,
    writes: Arc<Mutex<HashMap<TopicId, WriteState>>>,
    /// Test hubs own a private directory so one test's persisted bodies are
    /// never another's warm snapshot (the nextest state dir is shared).
    #[cfg(test)]
    _scratch: Option<tempfile::TempDir>,
}

impl SnapshotStore {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            origin_epoch: 0,
            writes: Arc::default(),
            #[cfg(test)]
            _scratch: None,
        }
    }

    /// Stamp files written by this store with the daemon instance's `epoch`.
    pub(super) fn with_origin_epoch(mut self, epoch: u64) -> Self {
        self.origin_epoch = epoch;
        self
    }

    /// A store in a fresh directory that lives as long as the store.
    #[cfg(test)]
    pub(super) fn scratch() -> Self {
        let scratch = tempfile::tempdir().expect("scratch snapshot directory");
        let mut store = Self::new(scratch.path().join("view-snapshots"));
        store._scratch = Some(scratch);
        store
    }

    /// The persisted body for `topic`, or `None` when the directory is not a
    /// private one we own, the file is absent, is not a regular file, is
    /// oversized, or carries another schema. Read through a no-follow
    /// descriptor so a planted symlink is never dereferenced.
    #[cfg(test)]
    pub(super) fn load(&self, topic: &TopicId) -> Option<String> {
        Self::load_path(&self.path(topic)).map(|loaded| loaded.body)
    }

    pub(super) fn load_path(path: &Path) -> Option<Loaded> {
        use std::io::Read as _;
        if thegn_core::fsperm::ensure_private_dir(path.parent()?).is_err() {
            return None;
        }
        let file = thegn_core::fsperm::open_regular_file_nofollow(path).ok()?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        if let Some(rest) = bytes.strip_prefix(SCHEMA.as_bytes()) {
            let line_end = rest.iter().position(|b| *b == b'\n')?;
            let (written_at_ms, origin_epoch) = parse_provenance(&rest[..line_end])?;
            let body = String::from_utf8(rest[line_end + 1..].to_vec()).ok()?;
            return Some(Loaded {
                body,
                written_at_ms: Some(written_at_ms),
                origin_epoch: Some(origin_epoch),
            });
        }
        let body = String::from_utf8(bytes.strip_prefix(SCHEMA_V1.as_bytes())?.to_vec()).ok()?;
        Some(Loaded {
            body,
            written_at_ms: None,
            origin_epoch: None,
        })
    }

    /// Persist `body` for `topic`: now when the topic has been quiet for a
    /// window, otherwise at the end of the current window (the newest body
    /// seen by then). Needs a Tokio runtime.
    pub(super) fn schedule(&self, topic: TopicId, body: Arc<str>) {
        let now = Instant::now();
        let at = {
            let mut writes = self.writes.lock().unwrap_or_else(|p| p.into_inner());
            let state = writes.entry(topic.clone()).or_default();
            match state.last {
                Some(last) if now.duration_since(last) < COALESCE => {
                    state.pending = Some(body);
                    if state.armed {
                        return;
                    }
                    state.armed = true;
                    last + COALESCE
                }
                _ => {
                    state.last = Some(now);
                    state.pending = None;
                    drop(writes);
                    self.spawn_write(self.path(&topic), body);
                    return;
                }
            }
        };
        let writes = self.writes.clone();
        let path = self.path(&topic);
        let origin = self.origin_epoch;
        drop(tokio::spawn(async move {
            tokio::time::sleep_until(at).await;
            let pending = {
                let mut writes = writes.lock().unwrap_or_else(|p| p.into_inner());
                let Some(state) = writes.get_mut(&topic) else {
                    return;
                };
                state.armed = false;
                let pending = state.pending.take();
                if pending.is_some() {
                    state.last = Some(Instant::now());
                }
                pending
            };
            if let Some(body) = pending {
                write_in_background(path, body, origin);
            }
        }));
    }

    fn spawn_write(&self, path: PathBuf, body: Arc<str>) {
        write_in_background(path, body, self.origin_epoch);
    }

    /// Write every body still waiting for its window to close, on the calling
    /// thread. For a graceful shutdown, so the last change is not lost to the
    /// window it was waiting in.
    pub(super) fn flush_pending(&self) {
        let pending: Vec<(TopicId, Arc<str>)> = {
            let mut writes = self.writes.lock().unwrap_or_else(|p| p.into_inner());
            writes
                .iter_mut()
                .filter_map(|(topic, state)| state.pending.take().map(|body| (topic.clone(), body)))
                .collect()
        };
        for (topic, body) in pending {
            let path = self.path(&topic);
            if let Err(error) = write_snapshot_with(&path, body.as_bytes(), self.origin_epoch) {
                tracing::debug!(target: "thegn::views", %error, %topic, "warm view snapshot flush failed");
            }
        }
    }

    pub(super) fn path(&self, topic: &TopicId) -> PathBuf {
        let mut key = String::new();
        for byte in topic.to_string().bytes() {
            key.push_str(&format!("{byte:02x}"));
        }
        self.dir.join(format!("{key}.view"))
    }

    pub(super) fn remove(&self, topic: &TopicId) {
        // A body still waiting for its window must not resurrect the file.
        self.writes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(topic);
        let path = self.path(topic);
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(target: "thegn::views", %error, %topic, "removed worktree snapshot cleanup failed");
        }
    }
}

/// Write one snapshot atomically as an owner-only (0600) file inside a
/// private (0700, owned by us, not a symlink) directory. A refused directory
/// aborts the write, so nothing is ever persisted into a shared location; a
/// body that cannot fit under the total cap is refused outright rather than
/// written and then evicted.
#[cfg(test)]
pub(super) fn write_snapshot(path: &Path, body: &[u8]) -> std::io::Result<()> {
    write_snapshot_with(path, body, 0)
}

/// [`write_snapshot`] stamping the writing daemon's `origin_epoch`.
pub(super) fn write_snapshot_with(
    path: &Path,
    body: &[u8],
    origin_epoch: u64,
) -> std::io::Result<()> {
    let provenance = format!("written_at_ms={} origin_epoch={origin_epoch}\n", now_ms());
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "snapshot path has no parent",
        )
    })?;
    if (SCHEMA.len() + provenance.len() + body.len()) as u64 > MAX_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "view snapshot exceeds the persistence cap",
        ));
    }
    let name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "snapshot path has no file name",
            )
        })?;
    thegn_core::fsperm::ensure_private_dir(dir)?;
    // Publish through a held directory handle so a renamed or replaced
    // ancestor cannot redirect the write after the checks above.
    let private = thegn_core::fsperm::open_private_dir(dir)?;
    let mut bytes = Vec::with_capacity(SCHEMA.len() + provenance.len() + body.len());
    bytes.extend_from_slice(SCHEMA.as_bytes());
    bytes.extend_from_slice(provenance.as_bytes());
    bytes.extend_from_slice(body);
    private.write_owner_only_atomic(name, &bytes)?;
    evict_oldest(dir)
}

fn write_in_background(path: PathBuf, body: Arc<str>, origin_epoch: u64) {
    drop(tokio::task::spawn_blocking(move || {
        if let Err(error) = write_snapshot_with(&path, body.as_bytes(), origin_epoch) {
            tracing::debug!(target: "thegn::views", %error, "warm view snapshot write failed");
        }
    }));
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// `written_at_ms=<n> origin_epoch=<n>`, in that order and no other.
fn parse_provenance(line: &[u8]) -> Option<(u64, u64)> {
    let line = std::str::from_utf8(line).ok()?;
    let (written, origin) = line.split_once(' ')?;
    Some((
        written.strip_prefix("written_at_ms=")?.parse().ok()?,
        origin.strip_prefix("origin_epoch=")?.parse().ok()?,
    ))
}

fn evict_oldest(dir: &Path) -> std::io::Result<()> {
    let mut rows = Vec::new();
    let mut total = 0u64;
    for item in std::fs::read_dir(dir)? {
        let path = item?.path();
        if path.extension().is_none_or(|ext| ext != "view") {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        total = total.saturating_add(metadata.len());
        rows.push((metadata.modified().ok(), path, metadata.len()));
    }
    rows.sort_by_key(|(modified, path, _)| (*modified, path.clone()));
    for (_, path, size) in rows {
        if total <= MAX_BYTES {
            break;
        }
        std::fs::remove_file(path)?;
        total = total.saturating_sub(size);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_header_is_required_and_body_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path().to_path_buf());
        let topic = TopicId::Weather;
        let path = store.path(&topic);
        write_snapshot(&path, br#"{"reading":null}"#).unwrap();
        assert_eq!(store.load(&topic).as_deref(), Some(r#"{"reading":null}"#));
        std::fs::write(path, b"schema=3\n{}").unwrap();
        assert_eq!(store.load(&topic), None);
    }

    #[test]
    fn a_written_body_carries_its_time_and_writer_and_a_v1_file_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path().to_path_buf());
        let path = store.path(&TopicId::Status);
        let before = now_ms();
        write_snapshot_with(&path, br#"{"n":1}"#, 77).unwrap();
        let loaded = SnapshotStore::load_path(&path).unwrap();
        assert_eq!(loaded.body, r#"{"n":1}"#);
        assert_eq!(loaded.origin_epoch, Some(77));
        assert!(loaded.written_at_ms.unwrap() >= before);

        // A body-only file from before provenance existed: loads, time unknown.
        std::fs::write(&path, b"schema=1\n{\"n\":0}").unwrap();
        let old = SnapshotStore::load_path(&path).unwrap();
        assert_eq!(old.body, r#"{"n":0}"#);
        assert_eq!((old.written_at_ms, old.origin_epoch), (None, None));

        // A damaged provenance line is not guessed at.
        std::fs::write(&path, b"schema=2\nwritten_at_ms=x origin_epoch=1\n{}").unwrap();
        assert_eq!(SnapshotStore::load_path(&path), None);
    }

    /// M4: the last change inside a coalescing window is written when the
    /// window closes, and a flush at shutdown writes what is still waiting.
    #[tokio::test(start_paused = true)]
    async fn the_last_change_in_a_window_is_written_at_its_trailing_edge() {
        let dir = tempfile::tempdir().unwrap();
        let store = SnapshotStore::new(dir.path().to_path_buf()).with_origin_epoch(5);
        let topic = TopicId::Status;
        let wait_for = |expected: &'static str| {
            let store = &store;
            let topic = topic.clone();
            async move {
                for _ in 0..500 {
                    if store.load(&topic).as_deref() == Some(expected) {
                        return;
                    }
                    // The write runs on a real blocking thread.
                    std::thread::sleep(Duration::from_millis(5));
                    tokio::task::yield_now().await;
                }
                panic!("{expected} was never persisted");
            }
        };
        store.schedule(topic.clone(), Arc::from(r#"{"n":1}"#));
        wait_for(r#"{"n":1}"#).await;
        // Two more changes inside the window: only the newest survives, and
        // nothing is written until the window closes.
        store.schedule(topic.clone(), Arc::from(r#"{"n":2}"#));
        store.schedule(topic.clone(), Arc::from(r#"{"n":3}"#));
        tokio::time::advance(COALESCE / 2).await;
        tokio::task::yield_now().await;
        assert_eq!(store.load(&topic).as_deref(), Some(r#"{"n":1}"#));
        tokio::time::advance(COALESCE).await;
        wait_for(r#"{"n":3}"#).await;

        // A change that is still inside a window when the daemon stops.
        store.schedule(topic.clone(), Arc::from(r#"{"n":4}"#));
        store.flush_pending();
        assert_eq!(store.load(&topic).as_deref(), Some(r#"{"n":4}"#));
        assert_eq!(
            SnapshotStore::load_path(&store.path(&topic))
                .unwrap()
                .origin_epoch,
            Some(5)
        );
    }

    #[test]
    fn eviction_is_oldest_first_and_stays_under_the_total_cap() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.view");
        let new = dir.path().join("new.view");
        write_snapshot(&old, &vec![b'a'; (MAX_BYTES / 2) as usize]).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        write_snapshot(&new, &vec![b'b'; (MAX_BYTES / 2 + 1) as usize]).unwrap();
        assert!(!old.exists());
        assert!(new.exists());
    }

    #[test]
    fn snapshots_are_owner_only_in_a_private_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("view-snapshots");
        let store = SnapshotStore::new(sub.clone());
        let path = store.path(&TopicId::Weather);
        write_snapshot(&path, b"{}").unwrap();
        // `None` on platforms without mode bits (owner-only DACL instead).
        assert!(matches!(
            thegn_core::fsperm::mode_bits(&path).unwrap(),
            None | Some(0o600)
        ));
        assert!(matches!(
            thegn_core::fsperm::mode_bits(&sub).unwrap(),
            None | Some(0o700)
        ));
    }

    #[test]
    fn an_oversized_body_is_refused_and_a_symlinked_directory_is_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.view");
        let too_big = vec![b'x'; MAX_BYTES as usize];
        assert!(write_snapshot(&path, &too_big).is_err());
        assert!(!path.exists());
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        // A platform that cannot make a symlink has nothing to refuse here.
        if thegn_core::fsperm::create_symlink(&real, &link, true).is_ok() {
            assert!(write_snapshot(&link.join("x.view"), b"{}").is_err());
            assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
        }
    }
}
