//! The shell's small file I/O: where the window's session, settings and
//! geometry are written and read between runs.
//!
//! This is the shell boundary for the filesystem (a ratchet keeps `std::fs`
//! out of the rest of the client). Writes go through a sibling temp file and a
//! rename, so a crash mid-write leaves the previous document, never half of a
//! new one.

use std::io;
use std::path::Path;

use crate::app::layout_restore::LayoutRestore;

/// Replace `path` with `contents`, creating its directory first.
pub(super) fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, path)
}

/// Write the window's layout, unless a saved one still waits for the daemon's
/// roster (or for a daemon that never answers): that one is not overwritten by
/// what this run shows meanwhile.
pub(super) fn save_layout(restore: &LayoutRestore, path: &Path, doc: &str) -> io::Result<()> {
    if restore.pending() {
        return Ok(());
    }
    write_atomic(path, doc)
}

/// Replace `path` with `contents` the way a file holding private text must be
/// written: created owner-only (0600 on unix), never through a symlink, and
/// swapped in by rename so a reader sees the old document or the new one.
///
/// The text is written to a fresh sibling `.<name>.<pid>.tmp` opened with
/// `create_new` (`O_CREAT|O_EXCL`), which fails instead of following a
/// symlink or reusing a file someone planted at that name; a stale one of our
/// own is removed once (removing a symlink removes the link, not its target)
/// and the create retried. The final rename replaces whatever is at `path`,
/// a symlink included, without following it. The directory is not created: a
/// receipt belongs where its owner already put it.
pub(super) fn write_private_atomic(path: &Path, contents: &str) -> io::Result<()> {
    use std::io::Write as _;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let open = || {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&tmp)
    };
    let mut file = match open() {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(&tmp)?;
            open()?
        }
        other => other?,
    };
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.flush());
    drop(file);
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        // best-effort: the write already failed; do not leave the temp behind.
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// `path`'s text, or empty only when it has not been created yet.
pub(super) fn read_or_empty_if_missing(path: &Path) -> io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(src) => Ok(src),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::UiAction;
    use crate::app::{App, Effect, UiEvent};
    use crate::demo;
    use crate::net::NetEvent;
    use crate::theme::Theme;
    use std::time::Duration;
    use thegn_gfx::pacing::Instant;

    /// Deliver `ev`, then send every save the app asks for down the shell's
    /// save path. Returns the last document it asked to save.
    fn save_after(
        app: &mut App,
        restore: &mut LayoutRestore,
        path: &Path,
        ev: UiEvent,
    ) -> Option<String> {
        if let UiEvent::Net(net) = &ev {
            restore.observe(net);
        }
        let mut fx = app.update(ev);
        fx.extend(app.restore_when_ready(restore));
        fx.extend(app.update(UiEvent::Deadline {
            now: Instant::now() + Duration::from_secs(60),
        }));
        let mut last = None;
        for effect in fx {
            if let Effect::PersistSession(doc) = effect {
                save_layout(restore, path, &doc).unwrap();
                last = Some(doc);
            }
        }
        last
    }

    #[test]
    fn a_pending_or_failed_roster_leaves_the_layout_file_byte_identical() {
        let dir = scratch("layout");
        let path = dir.join("gui-session.json");
        let saved = "the saved layout\n";
        std::fs::write(&path, saved).unwrap();
        let mut restore = LayoutRestore::new(Some(saved.into()));
        let mut app = App::new(Theme::default(), false);
        app.await_restore();
        let mut held = 0;
        for ev in [
            UiEvent::Resized {
                width: 1600,
                height: 1000,
            },
            UiEvent::CellSize { w: 10.0, h: 20.0 },
            UiEvent::Net(NetEvent::Hello {
                server: "build-host-1".into(),
            }),
            UiEvent::Net(NetEvent::worktrees(demo::worktrees())),
            UiEvent::Action(UiAction::NewSession),
            UiEvent::Net(NetEvent::Notice("sessions.list: refused".into())),
            UiEvent::Action(UiAction::SplitRight),
        ] {
            held += usize::from(save_after(&mut app, &mut restore, &path, ev).is_some());
            assert_eq!(std::fs::read(&path).unwrap(), saved.as_bytes());
        }
        assert!(held > 0, "a save was attempted while the gate was shut");
        let ev = UiEvent::Net(NetEvent::sessions(Vec::new()));
        let doc = save_after(&mut app, &mut restore, &path, ev).expect("saved after the gate");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), doc);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_write_creates_the_directory_replaces_the_file_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("thegn-gui-files-{}", std::process::id()));
        let path = dir.join("nested").join("doc.json");
        write_atomic(&path, "one").unwrap();
        write_atomic(&path, "two").unwrap();
        assert_eq!(read_or_empty_if_missing(&path).unwrap(), "two");
        assert!(!dir.join("nested").join("doc.json.tmp").exists());
        assert_eq!(read_or_empty_if_missing(&dir.join("absent")).unwrap(), "");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_existing_unreadable_path_is_not_treated_as_a_missing_file() {
        let dir = std::env::temp_dir().join(format!("thegn-gui-files-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_or_empty_if_missing(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("thegn-gui-private-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn a_private_write_is_owner_only_replaces_atomically_and_leaves_no_temp() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("mode");
        let path = dir.join("receipt.txt");
        write_private_atomic(&path, "one").unwrap();
        write_private_atomic(&path, "two").unwrap();
        assert_eq!(read_or_empty_if_missing(&path).unwrap(), "two");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a receipt holds terminal text");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("receipt.txt")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_private_write_never_follows_a_symlink_at_the_path_or_the_temp_name() {
        let dir = scratch("link");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        // A symlink at the destination is replaced, not written through.
        let path = dir.join("receipt.txt");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        write_private_atomic(&path, "secret").unwrap();
        assert_eq!(read_or_empty_if_missing(&victim).unwrap(), "keep");
        assert_eq!(read_or_empty_if_missing(&path).unwrap(), "secret");
        assert!(
            !std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // A symlink planted at the temp name is removed, not written through.
        let tmp = dir.join(format!(".receipt.txt.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        write_private_atomic(&path, "again").unwrap();
        assert_eq!(read_or_empty_if_missing(&victim).unwrap(), "keep");
        assert_eq!(read_or_empty_if_missing(&path).unwrap(), "again");
        assert!(!tmp.exists() && std::fs::symlink_metadata(&tmp).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_private_write_does_not_create_the_directory_and_rejects_a_bare_root() {
        let dir =
            std::env::temp_dir().join(format!("thegn-gui-private-absent-{}", std::process::id()));
        assert!(write_private_atomic(&dir.join("x").join("receipt.txt"), "t").is_err());
        assert!(!dir.exists());
        assert!(write_private_atomic(Path::new("/"), "t").is_err());
    }
}
