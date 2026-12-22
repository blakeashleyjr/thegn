//! Export a pane's time-travel replay ring as an asciicast `.cast` file — the
//! `export-cast` palette action and the replay overlay's `e` key. Both dispatch
//! `export_recording` to a blocking worker, which reuses the pure asciicast writer
//! through the recording's cast export method and writes owner-only under
//! the same per-profile recordings dir the daemon recorder uses. The export is
//! a *tail* — only what the `[replay]` budget still holds. When earlier history
//! has been evicted or truncated, the returned message calls that out as partial.

use std::io::BufWriter;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use thegn_core::config::Config;

use crate::panes::Panes;

/// Export the pane's retained recording, returning a user-facing status line
/// (path + covered span on success; a clear reason naming `[replay]` when there
/// is nothing to export).
pub(crate) fn export_pane_cast(panes: &Panes, pane_id: u32, cfg: &Config) -> String {
    const DISABLED: &str = "Replay is disabled ([replay] enabled = false) — nothing to export";
    let Some(pane) = panes.table.get(&pane_id) else {
        if !cfg.replay.enabled {
            // With replay off the setting is still the first thing to fix,
            // even when the pane is missing (e.g. awaiting rematerialization).
            return DISABLED.to_string();
        }
        // A dead leaf awaiting respawn (or a stale focus id) has no live pane:
        // blaming `[replay]` here sent users to a setting that was already on.
        return "Replay: no live pane to export (it may be restarting)".to_string();
    };
    let Some(rec) = pane.recording() else {
        return DISABLED.to_string();
    };
    export_recording(rec.clone(), pane_id, cfg)
}

/// Write a cloned recording on a blocking worker.
pub(crate) fn export_recording(
    rec: crate::replay::Recording,
    pane_id: u32,
    cfg: &Config,
) -> String {
    if rec.is_empty() {
        return "Replay: nothing recorded for this pane yet".to_string();
    }
    let dir = cfg.recording.resolved_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return format!("Export failed: could not create {}: {e}", dir.display());
    }
    crate::platform::restrict_dir_owner_only(&dir);
    let directory = match open_export_directory(&dir) {
        Ok(directory) => directory,
        Err(e) => return format!("Export failed: could not open {}: {e}", dir.display()),
    };
    let (path, file) = match create_export_file(&dir, pane_id, directory.as_ref()) {
        Ok(file) => file,
        Err(e) => return format!("Export failed: {e}"),
    };
    match write_or_remove(&path, file, directory.as_ref(), |out| rec.export_cast(out)) {
        Ok(span_ms) => export_message(span_ms, rec.history_truncated(), &path),
        Err(e) => format!("Export failed: {e}"),
    }
}

/// Run `write` into the freshly created export file, deleting the file when the
/// write fails: a failed export must not leave a truncated `.cast` behind that
/// looks like a finished recording (and piles up on every retry, e.g. on a
/// full disk).
fn write_or_remove(
    path: &Path,
    file: std::fs::File,
    directory: Option<&std::fs::File>,
    write: impl FnOnce(BufWriter<std::fs::File>) -> std::io::Result<u64>,
) -> std::io::Result<u64> {
    let cleanup_file = match file.try_clone() {
        Ok(file) => file,
        Err(error) => {
            if let Err(cleanup_error) = remove_export_file(path, directory, &file) {
                tracing::debug!(target: "thegn::replay", %cleanup_error, path = %path.display(), "could not remove partial cast export");
            }
            return Err(error);
        }
    };
    let result = write(BufWriter::new(file));
    if result.is_err()
        && let Err(error) = remove_export_file(path, directory, &cleanup_file)
    {
        tracing::debug!(target: "thegn::replay", %error, path = %path.display(), "could not remove partial cast export");
    }
    result
}

fn open_export_directory(_dir: &Path) -> std::io::Result<Option<std::fs::File>> {
    #[cfg(unix)]
    {
        std::fs::File::open(_dir).map(Some)
    }
    #[cfg(not(unix))]
    {
        Ok(None)
    }
}

fn remove_export_file(
    path: &Path,
    directory: Option<&std::fs::File>,
    file: &std::fs::File,
) -> std::io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing filename"))?;
    let parent_path = path.parent().unwrap_or_else(|| Path::new("."));
    let parent = directory.unwrap_or(file);
    crate::platform::unlink_cleanup_file_at(parent, parent_path, name, file)
}

fn export_message(span_ms: u64, truncated: bool, path: &Path) -> String {
    if truncated {
        format!(
            "Exported {} of partial history (earlier output evicted) → {}",
            fmt_span(span_ms),
            path.display()
        )
    } else {
        format!(
            "Exported {} of history → {}",
            fmt_span(span_ms),
            path.display()
        )
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

fn create_export_file(
    dir: &Path,
    pane_id: u32,
    directory: Option<&std::fs::File>,
) -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
    static NEXT_EXPORT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..32 {
        let sequence = NEXT_EXPORT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "pane{pane_id}_{}_{}_{}.cast",
            now_ms(),
            std::process::id(),
            sequence
        ));
        match create_export_file_at(&path, directory) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique cast filename",
    ))
}

fn create_export_file_at(
    path: &Path,
    directory: Option<&std::fs::File>,
) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    if let Some(directory) = directory {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;

        let name = std::ffi::CString::new(
            path.file_name()
                .ok_or_else(|| std::io::Error::other("missing filename"))?
                .as_bytes(),
        )
        .map_err(std::io::Error::other)?;
        // SAFETY: `name` is one filename component and the descriptor is a
        // retained recordings-directory handle. The flags make creation
        // exclusive, owner-only and resistant to symlink substitution.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                0o600,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a new owned descriptor.
        return Ok(unsafe { std::fs::File::from_raw_fd(fd) });
    }
    crate::platform::create_private_file_new(path)
}

/// Compact human duration for the export toast (e.g. `2m03s`, `12s`, `340ms`).
fn fmt_span(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else if s > 0 {
        format!("{s}s")
    } else {
        format!("{ms}ms")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        create_export_file, export_message, export_pane_cast, fmt_span, open_export_directory,
        write_or_remove,
    };
    use crate::replay::Recording;
    use thegn_core::config::ReplayConfig;

    #[test]
    fn fmt_span_reads_naturally() {
        assert_eq!(fmt_span(340), "340ms");
        assert_eq!(fmt_span(12_000), "12s");
        assert_eq!(fmt_span(123_000), "2m03s");
    }

    /// Regression: exporting a pane id with no live pane (a crashed sole pane
    /// waiting for respawn) claimed `[replay]` was disabled even when it was on.
    #[test]
    fn missing_pane_is_not_reported_as_replay_disabled() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let panes = crate::panes::Panes::new(tx);
        let mut cfg = thegn_core::config::Config::default();
        cfg.replay.enabled = true;
        let msg = export_pane_cast(&panes, 42, &cfg);
        assert!(!msg.contains("enabled = false"), "{msg}");
        assert!(msg.contains("no live pane"), "{msg}");
    }

    /// Regression: with replay off and an empty pane table (e.g. a sole pane
    /// awaiting rematerialization) the message must still name the setting.
    #[test]
    fn missing_pane_with_replay_disabled_names_the_setting() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let panes = crate::panes::Panes::new(tx);
        let mut cfg = thegn_core::config::Config::default();
        cfg.replay.enabled = false;
        let msg = export_pane_cast(&panes, 42, &cfg);
        assert!(msg.contains("[replay]"), "{msg}");
        assert!(msg.contains("enabled = false"), "{msg}");
    }

    #[test]
    fn export_message_preserves_complete_wording_and_labels_partial_history() {
        let path = std::path::Path::new("recordings/pane1.cast");
        assert_eq!(
            export_message(12_000, false, path),
            "Exported 12s of history → recordings/pane1.cast"
        );
        assert!(export_message(12_000, true, path).contains("partial history"));
    }

    #[test]
    fn export_message_uses_recording_truncation_state() {
        let cfg = ReplayConfig {
            max_bytes_per_pane: 140,
            max_duration_secs: 0,
            keyframe_interval_ms: u64::MAX,
            keyframe_interval_bytes: u64::MAX,
            ..ReplayConfig::default()
        };
        let mut recording = Recording::from_config(&cfg, 24, 80);
        let epoch = recording.epoch();
        recording.push_bytes(b"\x1b[2;3H  ", epoch);
        recording.push_bytes(b"X", epoch + Duration::from_millis(1));

        assert!(recording.history_truncated());
        assert!(
            export_message(
                1,
                recording.history_truncated(),
                std::path::Path::new("recordings/pane1.cast")
            )
            .contains("partial history")
        );
    }

    /// Regression: a write error mid-export left a truncated `.cast` file in
    /// the recordings dir that looked like a finished export.
    #[test]
    fn failed_export_removes_the_partial_file() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let directory = open_export_directory(dir.path()).unwrap();
        let (path, file) = create_export_file(dir.path(), 3, directory.as_ref()).unwrap();
        let result = write_or_remove(&path, file, directory.as_ref(), |mut out| {
            out.write_all(b"{\"version\": 2}\n")?;
            out.flush()?;
            Err(std::io::Error::other("disk full"))
        });
        assert!(result.is_err());
        assert!(!path.exists(), "partial export must be removed");

        let directory = open_export_directory(dir.path()).unwrap();
        let (path, file) = create_export_file(dir.path(), 3, directory.as_ref()).unwrap();
        let result = write_or_remove(&path, file, directory.as_ref(), |mut out| {
            out.write_all(b"ok\n")?;
            out.flush()?;
            Ok(5)
        });
        assert_eq!(result.unwrap(), 5);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ok\n");
    }

    #[cfg(unix)]
    #[test]
    fn failed_export_cleanup_stays_anchored_to_created_directory() {
        use std::io::Write;

        let parent = tempfile::tempdir().unwrap();
        let configured = parent.path().join("recordings");
        std::fs::create_dir(&configured).unwrap();
        let directory = open_export_directory(&configured).unwrap();
        let (path, file) = create_export_file(&configured, 9, directory.as_ref()).unwrap();
        let name = path.file_name().unwrap().to_owned();
        let moved = parent.path().join("recordings-moved");
        std::fs::rename(&configured, &moved).unwrap();
        std::fs::create_dir(&configured).unwrap();
        let replacement_entry = configured.join(&name);
        std::fs::write(&replacement_entry, b"keep me").unwrap();

        let result = write_or_remove(&path, file, directory.as_ref(), |mut out| {
            out.write_all(b"partial")?;
            Err(std::io::Error::other("simulated write failure"))
        });

        assert!(result.is_err());
        assert!(
            !moved.join(&name).exists(),
            "partial export is removed from original directory"
        );
        assert_eq!(std::fs::read(replacement_entry).unwrap(), b"keep me");
    }

    #[test]
    fn cast_export_files_are_created_exclusively_with_distinct_paths() {
        let dir = tempfile::tempdir().unwrap();
        let directory = open_export_directory(dir.path()).unwrap();
        let (first_path, _first) = create_export_file(dir.path(), 7, directory.as_ref()).unwrap();
        let (second_path, _second) = create_export_file(dir.path(), 7, directory.as_ref()).unwrap();

        assert_ne!(first_path, second_path);
        assert!(first_path.exists());
        assert!(second_path.exists());
    }
}
