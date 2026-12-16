//! Persistent identity for resources created by this thegn root.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::Context;

use super::{CONTROLLER_KEY, HOST_KEY};

pub const CONTROLLER_ID_FILE: &str = "controller-id";

/// Internal label used to reject provider metadata with conflicting scope tags.
pub(super) const OWNERSHIP_CONFLICT_KEY: &str = "thegn-internal:ownership-conflict";

#[derive(Debug)]
pub enum ControllerIdError {
    Io(std::io::Error),
    Malformed,
    NotOwned,
    Linked,
    /// The id is still hard-linked to a leftover publish temporary that could
    /// not be removed.
    StrayTemporary(PathBuf, std::io::Error),
}

impl fmt::Display for ControllerIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "controller id I/O failed: {error}"),
            Self::Malformed => f.write_str("controller id file is malformed"),
            Self::NotOwned => f.write_str("controller id file is not owned by the current user"),
            Self::Linked => f.write_str("controller id file is linked or not a regular file"),
            Self::StrayTemporary(path, error) => write!(
                f,
                "controller id file is still hard-linked to the leftover temporary {} \
                 (remove it by hand): {error}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ControllerIdError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) | Self::StrayTemporary(_, error) => Some(error),
            Self::Malformed | Self::NotOwned | Self::Linked => None,
        }
    }
}

impl From<std::io::Error> for ControllerIdError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

fn publish_temporary_name(id: &str) -> String {
    format!(".{CONTROLLER_ID_FILE}.tmp-{id}")
}

/// Remove a publish temporary, treating an already-removed one as done: a
/// concurrent reader may have removed it as a stray link (see
/// `remove_stray_publish_link_from`).
fn remove_publish_temporary(temporary: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(temporary) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// When the only extra hard link of the open id file is this root's own publish
/// temporary for `id` (a minter that has not unlinked it yet, or whose cleanup
/// failed), remove that temporary and confirm the file now has a single link.
fn remove_stray_publish_link_from(
    temporary_root: &Path,
    file: &std::fs::File,
    metadata: &std::fs::Metadata,
    id: &str,
) -> Result<(), ControllerIdError> {
    if thegn_core::fsperm::extra_hard_links(metadata) != 1 {
        return Err(ControllerIdError::Linked);
    }
    let temporary = temporary_root.join(publish_temporary_name(id));
    match std::fs::symlink_metadata(&temporary) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(ControllerIdError::Linked),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A concurrent reader or minter may have just removed it.
            return single_link_after_cleanup(file);
        }
        Err(_) => return Err(ControllerIdError::Linked),
    }
    remove_stray_publish_link_after_lookup(temporary_root, file, &temporary, || {})
}

fn remove_stray_publish_link_after_lookup(
    temporary_root: &Path,
    file: &std::fs::File,
    temporary: &Path,
    after_lookup: impl FnOnce(),
) -> Result<(), ControllerIdError> {
    after_lookup();
    let temporary_file = match thegn_core::fsperm::open_regular_file_nofollow(temporary) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return single_link_after_cleanup(file);
        }
        Err(_) => return Err(ControllerIdError::Linked),
    };
    let same = file
        .try_clone()
        .and_then(same_file::Handle::from_file)
        .and_then(|ours| same_file::Handle::from_file(temporary_file).map(|other| ours == other));
    if !matches!(same, Ok(true)) {
        return Err(ControllerIdError::Linked);
    }
    if !trusted_publish_directory(temporary_root) {
        return Err(ControllerIdError::StrayTemporary(
            temporary.to_path_buf(),
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        ));
    }
    remove_publish_temporary(temporary)
        .map_err(|error| ControllerIdError::StrayTemporary(temporary.to_path_buf(), error))?;
    thegn_core::fsperm::sync_parent_dir(temporary_root)?;
    single_link_after_cleanup(file)
}

fn trusted_publish_directory(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.is_dir() || !thegn_core::fsperm::owned_by_current_user(&metadata) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o022 == 0
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn single_link_after_cleanup(file: &std::fs::File) -> Result<(), ControllerIdError> {
    let metadata = file.metadata()?;
    thegn_core::fsperm::ensure_single_link_regular_file(&metadata)
        .map_err(|_| ControllerIdError::Linked)
}

fn read_existing(path: &Path) -> Result<String, ControllerIdError> {
    let temporary_root = path.parent().ok_or(ControllerIdError::Linked)?;
    read_existing_with_temporary_root(path, temporary_root)
}

fn read_existing_with_temporary_root(
    path: &Path,
    temporary_root: &Path,
) -> Result<String, ControllerIdError> {
    let file = thegn_core::fsperm::open_regular_file_nofollow(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::InvalidInput {
            ControllerIdError::Linked
        } else {
            ControllerIdError::Io(error)
        }
    })?;
    let metadata = file.metadata()?;
    if !thegn_core::fsperm::owned_by_current_user(&metadata) {
        return Err(ControllerIdError::NotOwned);
    }
    let linked = thegn_core::fsperm::ensure_single_link_regular_file(&metadata).is_err();

    let mut bytes = Vec::with_capacity(33);
    (&file).take(128).read_to_end(&mut bytes)?;
    if !linked {
        return parse_id(bytes);
    }
    // A linked file is refused unless its only other name is this root's own
    // publish temporary for the id it holds.
    let id = parse_id(bytes).map_err(|_| ControllerIdError::Linked)?;
    remove_stray_publish_link_from(temporary_root, &file, &metadata, &id)?;
    Ok(id)
}

fn parse_id(mut bytes: Vec<u8>) -> Result<String, ControllerIdError> {
    if bytes.len() == 128 {
        return Err(ControllerIdError::Malformed);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.len() != 32
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    {
        return Err(ControllerIdError::Malformed);
    }
    String::from_utf8(bytes).map_err(|_| ControllerIdError::Malformed)
}

/// Load the controller id from `root`, creating it once with exclusive,
/// owner-only publication when no id exists yet.
pub fn controller_id_in(root: &Path) -> Result<String, ControllerIdError> {
    let path = root.join(CONTROLLER_ID_FILE);
    match read_existing(&path) {
        Ok(id) => Ok(id),
        Err(ControllerIdError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(root)?;
            let mut random = [0_u8; 16];
            getrandom::fill(&mut random)
                .map_err(|error| ControllerIdError::Io(std::io::Error::other(error.to_string())))?;
            let mut id = String::with_capacity(33);
            for byte in random {
                use fmt::Write as _;
                write!(&mut id, "{byte:02x}").map_err(|_| ControllerIdError::Malformed)?;
            }
            let mut file_bytes = id.as_bytes().to_vec();
            file_bytes.push(b'\n');
            let temporary = root.join(publish_temporary_name(&id));
            thegn_core::fsperm::write_owner_only_new(&temporary, &file_bytes)?;
            let publish = std::fs::hard_link(&temporary, &path);
            let cleanup = remove_publish_temporary(&temporary);
            match (publish, cleanup) {
                (Ok(()), Ok(())) => {
                    thegn_core::fsperm::sync_parent_dir(root)?;
                    Ok(id)
                }
                (Ok(()), Err(error)) => Err(ControllerIdError::Io(error)),
                (Err(publish_error), cleanup_result) => {
                    cleanup_result?;
                    if publish_error.kind() == std::io::ErrorKind::AlreadyExists {
                        read_existing(&path)
                    } else {
                        Err(ControllerIdError::Io(publish_error))
                    }
                }
            }
        }
        Err(error) => Err(error),
    }
}

/// Choose the file `controller_id` reads: the state-root `new` when it exists or
/// the promotion moved `legacy` there, else `legacy`.
///
/// Fails closed: when `new` is still absent but something sits at `legacy` (a
/// symlink, a foreign file, or a rename that failed), the legacy path is used so
/// [`controller_id_in`] either reads that id or refuses. A fresh id is never
/// minted while a legacy id exists (a minted id would orphan every machine
/// labelled with the old one).
fn resolve_controller_id_path(legacy: &Path, new: &Path) -> std::path::PathBuf {
    let chosen = crate::state_promote::promote(legacy, new, "controller id");
    if chosen.as_path() == new
        && std::fs::symlink_metadata(new).is_err()
        && std::fs::symlink_metadata(legacy).is_ok()
    {
        return legacy.to_path_buf();
    }
    chosen
}

/// Load the controller id for provider creation: `$XDG_STATE_HOME/thegn/controller-id`
/// (THE-2057), promoted once from the pre-THE-2057 `~/.thegn/controller-id`.
pub fn controller_id() -> anyhow::Result<String> {
    let new = crate::state_promote::state_root().join(CONTROLLER_ID_FILE);
    let legacy = thegn_core::util::thegn_dir().join(CONTROLLER_ID_FILE);
    let path = resolve_controller_id_path(&legacy, &new);
    let root = path
        .parent()
        .context("vps: controller id path has no parent; refusing to create")?;
    if path == new && std::fs::symlink_metadata(root).is_err() {
        thegn_core::fsperm::ensure_private_dir(root).with_context(|| {
            format!(
                "vps: cannot create the state directory {}; refusing to create",
                root.display()
            )
        })?;
    }
    let result = controller_id_in(root);
    let result = match result {
        Err(ControllerIdError::Linked) if path == new => {
            read_existing_with_temporary_root(&path, legacy.parent().unwrap_or(&legacy))
        }
        result => result,
    };
    result.with_context(|| {
        format!(
            "vps: cannot load the controller id at {}; refusing to create",
            path.display()
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    Ours,
    LegacyHost,
    Foreign,
    Unlabelled,
}

/// Classify provider labels against this controller and the legacy host scope.
pub fn classify_ownership(
    labels: &BTreeMap<String, String>,
    ours_ctl: &str,
    ours_host: &str,
) -> Ownership {
    if labels.contains_key(OWNERSHIP_CONFLICT_KEY) {
        return Ownership::Foreign;
    }
    if let Some(controller) = labels.get(CONTROLLER_KEY) {
        return if controller == ours_ctl {
            Ownership::Ours
        } else {
            Ownership::Foreign
        };
    }
    match labels.get(HOST_KEY) {
        Some(host) if host == ours_host => Ownership::LegacyHost,
        Some(_) => Ownership::Foreign,
        None => Ownership::Unlabelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_controller_id(value: &str) -> bool {
        value.len() == 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    #[test]
    fn controller_id_is_created_once_and_stable() {
        let root = tempfile::tempdir().unwrap();
        let first = controller_id_in(root.path()).unwrap();
        let second = controller_id_in(root.path()).unwrap();
        assert!(is_controller_id(&first));
        assert_eq!(first, second);
        let mode = thegn_core::fsperm::mode_bits(&root.path().join(CONTROLLER_ID_FILE)).unwrap();
        assert!(mode.is_none() || mode == Some(0o600));
    }

    #[test]
    fn controller_id_differs_per_root() {
        let first_root = tempfile::tempdir().unwrap();
        let second_root = tempfile::tempdir().unwrap();
        let first = controller_id_in(first_root.path()).unwrap();
        let second = controller_id_in(second_root.path()).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn controller_id_refuses_a_symlinked_file() {
        if cfg!(unix) {
            let root = tempfile::tempdir().unwrap();
            let target = root.path().join("target");
            std::fs::write(&target, b"0123456789abcdef0123456789abcdef\n").unwrap();
            let id_path = root.path().join(CONTROLLER_ID_FILE);
            thegn_core::fsperm::create_symlink(&target, &id_path, false).unwrap();
            assert!(matches!(
                controller_id_in(root.path()),
                Err(ControllerIdError::Linked)
            ));
            assert_eq!(
                std::fs::read(&target).unwrap(),
                b"0123456789abcdef0123456789abcdef\n"
            );
        }
    }

    #[test]
    fn controller_id_refuses_malformed_contents_without_overwriting() {
        let root = tempfile::tempdir().unwrap();
        let id_path = root.path().join(CONTROLLER_ID_FILE);
        std::fs::write(&id_path, b"nothex").unwrap();
        assert!(matches!(
            controller_id_in(root.path()),
            Err(ControllerIdError::Malformed)
        ));
        assert_eq!(std::fs::read(id_path).unwrap(), b"nothex");
    }

    #[test]
    fn controller_id_refuses_a_hard_linked_file() {
        if cfg!(unix) {
            let root = tempfile::tempdir().unwrap();
            let id_path = root.path().join(CONTROLLER_ID_FILE);
            let other_path = root.path().join("other");
            std::fs::write(&id_path, b"0123456789abcdef0123456789abcdef\n").unwrap();
            std::fs::hard_link(&id_path, &other_path).unwrap();
            assert!(matches!(
                controller_id_in(root.path()),
                Err(ControllerIdError::Linked)
            ));
            assert_eq!(
                std::fs::read(other_path).unwrap(),
                b"0123456789abcdef0123456789abcdef\n"
            );
        }
    }

    /// The state a racing loser can observe, and the state a winner leaves
    /// behind when its temp cleanup fails: the id is published but its own
    /// `.controller-id.tmp-<id>` link is still present (nlink 2).
    #[test]
    fn controller_id_reads_through_its_own_leftover_publish_temporary() {
        if cfg!(unix) {
            let root = tempfile::tempdir().unwrap();
            let id = "0123456789abcdef0123456789abcdef";
            let id_path = root.path().join(CONTROLLER_ID_FILE);
            let temporary = root.path().join(publish_temporary_name(id));
            std::fs::write(&temporary, format!("{id}\n")).unwrap();
            std::fs::hard_link(&temporary, &id_path).unwrap();

            assert_eq!(controller_id_in(root.path()).unwrap(), id);
            assert!(
                std::fs::symlink_metadata(&temporary).is_err(),
                "the stray temporary link is removed"
            );
            assert_eq!(
                std::fs::read(&id_path).unwrap(),
                format!("{id}\n").as_bytes()
            );
            assert_eq!(
                controller_id_in(root.path()).unwrap(),
                id,
                "stable afterwards"
            );
        }
    }

    #[test]
    fn controller_id_rechecks_open_id_when_temporary_disappears_after_lookup() {
        if cfg!(unix) {
            let root = tempfile::tempdir().unwrap();
            let id = "0123456789abcdef0123456789abcdef";
            let id_path = root.path().join(CONTROLLER_ID_FILE);
            let temporary = root.path().join(publish_temporary_name(id));
            std::fs::write(&temporary, format!("{id}\n")).unwrap();
            std::fs::hard_link(&temporary, &id_path).unwrap();
            let file = thegn_core::fsperm::open_regular_file_nofollow(&id_path).unwrap();
            let metadata = file.metadata().unwrap();
            assert!(std::fs::symlink_metadata(&temporary).unwrap().is_file());

            let result =
                remove_stray_publish_link_after_lookup(root.path(), &file, &temporary, || {
                    std::fs::remove_file(&temporary).unwrap()
                });

            assert!(
                result.is_ok(),
                "opened id is single-linked after unlink: {result:?}"
            );
            assert_eq!(
                thegn_core::fsperm::extra_hard_links(&metadata),
                1,
                "the pre-unlink snapshot had the extra link"
            );
            single_link_after_cleanup(&file).unwrap();
        }
    }

    #[test]
    fn controller_id_reports_verified_strays_in_untrusted_directories() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("private");
        std::fs::create_dir(&root).unwrap();
        let alias = parent.path().join("untrusted");
        if !cfg!(unix) {
            return;
        }
        let id = "0123456789abcdef0123456789abcdef";
        let id_path = root.join(CONTROLLER_ID_FILE);
        let target_temporary = root.join(publish_temporary_name(id));
        std::fs::write(&target_temporary, format!("{id}\n")).unwrap();
        std::fs::hard_link(&target_temporary, &id_path).unwrap();
        thegn_core::fsperm::create_symlink(&root, &alias, true).unwrap();
        let temporary = alias.join(publish_temporary_name(id));
        let file = thegn_core::fsperm::open_regular_file_nofollow(&id_path).unwrap();
        let metadata = file.metadata().unwrap();
        assert!(std::fs::symlink_metadata(&temporary).unwrap().is_file());

        assert!(matches!(
            remove_stray_publish_link_from(&alias, &file, &metadata, id),
            Err(ControllerIdError::StrayTemporary(path, _)) if path == temporary
        ));
        assert!(
            target_temporary.is_file(),
            "manual cleanup path is preserved"
        );
    }

    #[test]
    fn controller_id_refuses_a_temporary_link_named_for_another_id() {
        if cfg!(unix) {
            let root = tempfile::tempdir().unwrap();
            let id_path = root.path().join(CONTROLLER_ID_FILE);
            let other = root
                .path()
                .join(publish_temporary_name("ffffffffffffffffffffffffffffffff"));
            std::fs::write(&id_path, b"0123456789abcdef0123456789abcdef\n").unwrap();
            std::fs::hard_link(&id_path, &other).unwrap();
            assert!(matches!(
                controller_id_in(root.path()),
                Err(ControllerIdError::Linked)
            ));
            assert!(other.is_file(), "an unrelated link is left alone");
        }
    }

    #[test]
    fn controller_id_refuses_a_temporary_name_that_is_a_different_file() {
        if cfg!(unix) {
            let root = tempfile::tempdir().unwrap();
            let id = "0123456789abcdef0123456789abcdef";
            let id_path = root.path().join(CONTROLLER_ID_FILE);
            let elsewhere = root.path().join("elsewhere");
            std::fs::write(&id_path, format!("{id}\n")).unwrap();
            std::fs::hard_link(&id_path, &elsewhere).unwrap();
            let temporary = root.path().join(publish_temporary_name(id));
            std::fs::write(&temporary, format!("{id}\n")).unwrap();
            assert!(matches!(
                controller_id_in(root.path()),
                Err(ControllerIdError::Linked)
            ));
            assert!(temporary.is_file(), "a different inode is never removed");
            assert!(elsewhere.is_file());
        }
    }

    /// A minter whose temporary was already removed by a concurrent reader
    /// still succeeds.
    #[test]
    fn publish_temporary_removal_tolerates_an_already_removed_temporary() {
        let root = tempfile::tempdir().unwrap();
        let temporary = root.path().join(publish_temporary_name("00"));
        remove_publish_temporary(&temporary).unwrap();
        std::fs::write(&temporary, b"x").unwrap();
        remove_publish_temporary(&temporary).unwrap();
        assert!(std::fs::symlink_metadata(&temporary).is_err());
    }

    #[test]
    fn concurrent_first_mints_agree_on_one_id() {
        for _ in 0..50 {
            let root = tempfile::tempdir().unwrap();
            let barrier = std::sync::Barrier::new(4);
            let ids: Vec<_> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..4)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            controller_id_in(root.path())
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap().unwrap())
                    .collect()
            });
            assert!(ids.windows(2).all(|pair| pair[0] == pair[1]));
            let leftovers: Vec<_> = std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name != CONTROLLER_ID_FILE)
                .collect();
            assert!(leftovers.is_empty(), "no temporaries left: {leftovers:?}");
        }
    }

    #[test]
    fn stray_temporary_error_names_the_file() {
        let error = ControllerIdError::StrayTemporary(
            PathBuf::from("/state/.controller-id.tmp-ab"),
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        );
        let text = error.to_string();
        assert!(text.contains("/state/.controller-id.tmp-ab"), "{text}");
        assert!(text.contains("remove it by hand"), "{text}");
    }

    #[test]
    fn controller_id_keeps_the_legacy_id_and_moves_it_to_the_state_root() {
        let state = thegn_core::testenv::IsolatedState::new();
        let legacy_root = state.thegn_dir();
        let legacy_id = controller_id_in(&legacy_root).unwrap();
        let legacy = legacy_root.join(CONTROLLER_ID_FILE);
        let new = crate::state_promote::state_root().join(CONTROLLER_ID_FILE);

        let id = controller_id().unwrap();

        assert_eq!(id, legacy_id, "the legacy id is kept, not re-minted");
        assert!(std::fs::symlink_metadata(&legacy).is_err(), "legacy gone");
        assert_eq!(
            std::fs::read(&new).unwrap(),
            format!("{legacy_id}\n").as_bytes()
        );
        assert!(new.starts_with(state.state_home()));
        assert_eq!(controller_id().unwrap(), legacy_id, "stable once promoted");
    }

    #[test]
    fn controller_id_recovers_leftover_publish_link_after_legacy_promotion() {
        if cfg!(unix) {
            let state = thegn_core::testenv::IsolatedState::new();
            let legacy_root = state.thegn_dir();
            let id = "0123456789abcdef0123456789abcdef";
            let legacy = legacy_root.join(CONTROLLER_ID_FILE);
            let temporary = legacy_root.join(publish_temporary_name(id));
            std::fs::create_dir_all(&legacy_root).unwrap();
            std::fs::write(&temporary, format!("{id}\n")).unwrap();
            std::fs::hard_link(&temporary, &legacy).unwrap();
            let new = crate::state_promote::state_root().join(CONTROLLER_ID_FILE);
            assert!(std::fs::symlink_metadata(&new).is_err());

            assert_eq!(controller_id().unwrap(), id);
            assert_eq!(std::fs::read(&new).unwrap(), format!("{id}\n").as_bytes());
            assert!(std::fs::symlink_metadata(&temporary).is_err());
        }
    }

    #[test]
    fn controller_id_mints_under_the_state_root_owner_only() {
        let state = thegn_core::testenv::IsolatedState::new();
        let id = controller_id().unwrap();
        assert!(is_controller_id(&id));
        let new = state.state_home().join("thegn").join(CONTROLLER_ID_FILE);
        let mode = thegn_core::fsperm::mode_bits(&new).unwrap();
        assert!(mode.is_none_or(|bits| bits == 0o600));
        let root_mode = thegn_core::fsperm::mode_bits(new.parent().unwrap()).unwrap();
        assert!(root_mode.is_none_or(|bits| bits == 0o700));
        assert!(
            std::fs::symlink_metadata(state.thegn_dir().join(CONTROLLER_ID_FILE)).is_err(),
            "nothing written at the legacy location"
        );
        assert_eq!(controller_id().unwrap(), id);
    }

    #[test]
    fn controller_id_refuses_rather_than_minting_over_a_symlinked_legacy() {
        let state = thegn_core::testenv::IsolatedState::new();
        let legacy_root = state.thegn_dir();
        std::fs::create_dir_all(&legacy_root).unwrap();
        let target = state.root().join("target-id");
        std::fs::write(&target, b"0123456789abcdef0123456789abcdef\n").unwrap();
        let legacy = legacy_root.join(CONTROLLER_ID_FILE);
        if thegn_core::fsperm::create_symlink(&target, &legacy, false).is_err() {
            return; // symlinks unavailable on this platform/account
        }

        assert!(controller_id().is_err(), "no fresh id beside a legacy one");
        assert!(
            std::fs::symlink_metadata(crate::state_promote::state_root().join(CONTROLLER_ID_FILE))
                .is_err(),
            "nothing minted under the state root"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"0123456789abcdef0123456789abcdef\n"
        );
    }

    #[test]
    fn controller_id_path_falls_back_to_the_legacy_root_when_the_move_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let legacy_root = tmp.path().join("legacy");
        let legacy_id = controller_id_in(&legacy_root).unwrap();
        let blocker = tmp.path().join("not-a-dir");
        std::fs::write(&blocker, b"").unwrap();
        let new = blocker.join(CONTROLLER_ID_FILE);

        let path = resolve_controller_id_path(&legacy_root.join(CONTROLLER_ID_FILE), &new);

        assert_eq!(path, legacy_root.join(CONTROLLER_ID_FILE));
        assert_eq!(controller_id_in(path.parent().unwrap()).unwrap(), legacy_id);
    }

    #[test]
    fn classify_ownership_matrix() {
        let mut labels = BTreeMap::new();
        labels.insert(CONTROLLER_KEY.into(), "ours".into());
        labels.insert(HOST_KEY.into(), "different-host".into());
        assert_eq!(classify_ownership(&labels, "ours", "host"), Ownership::Ours);

        labels.insert(CONTROLLER_KEY.into(), "other".into());
        assert_eq!(
            classify_ownership(&labels, "ours", "host"),
            Ownership::Foreign
        );
        labels.insert(HOST_KEY.into(), "host".into());
        assert_eq!(
            classify_ownership(&labels, "ours", "host"),
            Ownership::Foreign
        );

        labels.remove(CONTROLLER_KEY);
        assert_eq!(
            classify_ownership(&labels, "ours", "host"),
            Ownership::LegacyHost
        );
        labels.insert(HOST_KEY.into(), "other-host".into());
        assert_eq!(
            classify_ownership(&labels, "ours", "host"),
            Ownership::Foreign
        );
        labels.clear();
        assert_eq!(
            classify_ownership(&labels, "ours", "host"),
            Ownership::Unlabelled
        );
    }
}
