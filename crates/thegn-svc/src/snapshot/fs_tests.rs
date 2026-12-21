//! Filesystem semantics that require Unix symlinks or permission bits.

#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use thegn_core::snapshot_meta::{ArtifactMeta, SnapshotKey, SnapshotManifest};

use super::FsSnapshotStore;
use crate::snapshot::SnapshotStore;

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

fn manifest() -> SnapshotManifest {
    SnapshotManifest::new(
        Some("abcd1234"),
        "main",
        10,
        vec![ArtifactMeta {
            name: "bundle".into(),
            bytes: 4,
            sha256: "e".repeat(64),
        }],
    )
}

#[test]
fn refuses_symlink_destinations_and_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let id = "snapshot";
    let dir = s.snap_dir(&k, id).unwrap();
    s.prepare_dir(&dir).unwrap();
    let target = tmp.path().join("canary");
    fs::write(&target, b"safe").unwrap();
    std::os::unix::fs::symlink(&target, dir.join("bundle")).unwrap();
    assert!(s.put(&k, id, "bundle", b"clobber").is_err());
    assert!(s.get(&k, id, "bundle").is_err());
    assert_eq!(fs::read(target).unwrap(), b"safe");
}

#[test]
fn refuses_symlinked_staging_candidate() {
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let id = "snapshot";
    let dir = s.snap_dir(&k, id).unwrap();
    s.prepare_dir(&dir).unwrap();
    let target = tmp.path().join("canary");
    fs::write(&target, b"safe").unwrap();
    // This was the old predictable staging name. The new publication
    // chooses a random sibling and must never write through this link.
    std::os::unix::fs::symlink(&target, dir.join(".tmp-bundle")).unwrap();
    s.put(&k, id, "bundle", b"data").unwrap();
    assert_eq!(fs::read(target).unwrap(), b"safe");
}

#[test]
fn list_and_delete_refuse_symlinked_snapshot_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let outside = tmp.path().join("outside");
    let outside_store = store(&outside);
    let outside_manifest = manifest();
    outside_store
        .put(&k, &outside_manifest.id, "bundle", b"data")
        .unwrap();
    outside_store.put_manifest(&k, &outside_manifest).unwrap();
    let prefix_store = store(tmp.path());
    let committed = manifest();
    prefix_store
        .put(&k, &committed.id, "bundle", b"data")
        .unwrap();
    prefix_store.put_manifest(&k, &committed).unwrap();
    let prefix = prefix_store.root.join(k.prefix());
    std::os::unix::fs::symlink(
        outside.join(k.prefix()).join(&outside_manifest.id),
        prefix.join("linked-generation"),
    )
    .unwrap();

    assert!(s.list(&k).is_err());
    assert!(s.delete(&k, "linked-generation").is_err());
    assert_eq!(
        outside_store
            .get(&k, &outside_manifest.id, "bundle")
            .unwrap(),
        b"data"
    );
    assert_eq!(
        outside_store
            .get_manifest(&k, &outside_manifest.id)
            .unwrap(),
        outside_manifest
    );
}

#[test]
fn refuses_symlinked_snapshot_root_and_ancestor() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let target = outside.join("canary");
    fs::write(&target, b"keep").unwrap();
    let root_link = tmp.path().join("root-link");
    std::os::unix::fs::symlink(&outside, &root_link).unwrap();

    let root_store = store(&root_link);
    assert!(
        root_store
            .put(&key(), "gen-root", "bundle", b"bad")
            .is_err()
    );

    let parent_link = tmp.path().join("parent-link");
    std::os::unix::fs::symlink(&outside, &parent_link).unwrap();
    let parent_store = store(&parent_link.join("store"));
    assert!(
        parent_store
            .put(&key(), "gen-parent", "bundle", b"bad")
            .is_err()
    );
    assert_eq!(fs::read(target).unwrap(), b"keep");
    assert!(!outside.join(key().prefix()).exists());
}

#[test]
fn publication_tightens_existing_directories_to_owner_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("store");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
    let s = store(&root);
    let k = key();
    let m = manifest();

    s.put(&k, &m.id, "bundle", b"data").unwrap();
    s.put_manifest(&k, &m).unwrap();

    let mut directory = root;
    assert_eq!(
        thegn_core::fsperm::mode_bits(&directory).unwrap(),
        Some(0o700)
    );
    for component in Path::new(&k.prefix()).components() {
        directory.push(component.as_os_str());
        assert_eq!(
            thegn_core::fsperm::mode_bits(&directory).unwrap(),
            Some(0o700)
        );
    }
    directory.push(&m.id);
    assert_eq!(
        thegn_core::fsperm::mode_bits(&directory).unwrap(),
        Some(0o700)
    );
}

#[test]
fn newly_created_store_root_is_reopenable_after_acknowledged_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("new-parent/store");
    let first = store(&root);
    let k = key();
    let m = manifest();
    first.put(&k, &m.id, "bundle", b"data").unwrap();
    first.put_manifest(&k, &m).unwrap();

    let reopened = store(&root);
    assert_eq!(reopened.get_manifest(&k, &m.id).unwrap(), m);
    assert_eq!(reopened.get(&k, &m.id, "bundle").unwrap(), b"data");
}

#[test]
fn accepts_legacy_private_directories_and_rejects_writable_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let m = manifest();
    s.put(&k, &m.id, "bundle", b"data").unwrap();
    s.put_manifest(&k, &m).unwrap();

    let mut layout = vec![tmp.path().to_path_buf()];
    let mut directory = tmp.path().to_path_buf();
    for component in Path::new(&k.prefix()).components() {
        directory.push(component.as_os_str());
        layout.push(directory.clone());
    }
    let prefix = directory;
    let snapshot = prefix.join(&m.id);
    layout.push(snapshot.clone());
    for directory in &layout {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
    }

    assert_eq!(s.get_manifest(&k, &m.id).unwrap(), m);
    assert_eq!(s.get(&k, &m.id, "bundle").unwrap(), b"data");
    assert_eq!(s.list(&k).unwrap(), vec![m.clone()]);

    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(s.get_manifest(&k, &m.id).is_err());
    assert!(s.get(&k, &m.id, "bundle").is_err());
    assert!(s.list(&k).is_err());
}

#[test]
fn list_still_refuses_symlinked_snapshot_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let m = manifest();
    s.put_manifest(&k, &m).unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), tmp.path().join(k.prefix()).join("linked")).unwrap();
    let error = s.list(&k).unwrap_err();
    assert!(format!("{error:#}").contains("symlinked snapshot entry"));
}

#[test]
fn list_skips_stray_files_before_validating_their_names() {
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let m = manifest();
    s.put_manifest(&k, &m).unwrap();
    let prefix = tmp.path().join(k.prefix());
    fs::write(prefix.join("stray\\file"), b"junk").unwrap();
    fs::write(prefix.join(OsStr::from_bytes(b"stray-\xff")), b"junk").unwrap();

    assert_eq!(s.list(&k).unwrap(), vec![m]);
}

#[test]
fn publication_interrupted_between_link_and_unlink_stays_readable() {
    // `write_atomic` hard-links its staging file to the final name and then
    // unlinks the staging name. A crash in between leaves both links; the
    // published object must stay readable and the key listable.
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let m = manifest();
    s.put(&k, &m.id, "bundle", b"data").unwrap();
    s.put_manifest(&k, &m).unwrap();
    let dir = tmp.path().join(k.prefix()).join(&m.id);
    fs::hard_link(
        dir.join("manifest.json"),
        dir.join(".tmp-manifest.json-00112233445566778899aabbccddeeff"),
    )
    .unwrap();
    fs::hard_link(
        dir.join("bundle"),
        dir.join(".tmp-bundle-00112233445566778899aabbccddeeff"),
    )
    .unwrap();

    assert_eq!(s.get_manifest(&k, &m.id).unwrap(), m);
    assert_eq!(s.get(&k, &m.id, "bundle").unwrap(), b"data");
    assert_eq!(s.list(&k).unwrap(), vec![m]);
}

#[test]
fn reads_still_refuse_a_second_link_that_is_not_our_staging_file() {
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let m = manifest();
    s.put(&k, &m.id, "bundle", b"data").unwrap();
    let dir = tmp.path().join(k.prefix()).join(&m.id);
    let bundle = dir.join("bundle");

    // An alias outside the snapshot directory is unrelated.
    let outside = tmp.path().join("alias");
    fs::hard_link(&bundle, &outside).unwrap();
    let error = s.get(&k, &m.id, "bundle").unwrap_err();
    assert!(format!("{error:#}").contains("multiple links"), "{error:#}");
    fs::remove_file(&outside).unwrap();

    // Another object's staging namespace, malformed suffixes, and overlapping
    // names are not this file's staging alias.
    for staging in [
        ".tmp-patch-00112233445566778899aabbccddeeff",
        ".tmp-bundle-",
        ".tmp-bundle-short",
        ".tmp-bundle-00112233445566778899aabbccddeef",
        ".tmp-bundle-00112233445566778899aabbccddeeff0",
        ".tmp-bundle-00112233445566778899AABBCCDDEEFF",
        ".tmp-bundle-other-00112233445566778899aabbccddeeff",
    ] {
        let alias = dir.join(staging);
        fs::hard_link(&bundle, &alias).unwrap();
        let error = s.get(&k, &m.id, "bundle").unwrap_err();
        assert!(
            format!("{error:#}").contains("multiple links"),
            "{staging}: {error:#}"
        );
        fs::remove_file(&alias).unwrap();
    }

    // A valid staging alias alongside a third link is still refused.
    let valid_staging = dir.join(".tmp-bundle-00112233445566778899aabbccddeeff");
    fs::hard_link(&bundle, &valid_staging).unwrap();
    fs::hard_link(&bundle, &outside).unwrap();
    assert!(s.get(&k, &m.id, "bundle").is_err());
    fs::remove_file(&outside).unwrap();
    fs::remove_file(&valid_staging).unwrap();
}

#[test]
fn list_skips_stray_directories_whose_names_are_not_snapshot_ids() {
    let tmp = tempfile::tempdir().unwrap();
    let s = store(tmp.path());
    let k = key();
    let m = manifest();
    s.put_manifest(&k, &m).unwrap();
    let prefix = tmp.path().join(k.prefix());
    fs::create_dir(prefix.join("stray\\dir")).unwrap();
    fs::create_dir(prefix.join(OsStr::from_bytes(b"stray-\xff"))).unwrap();

    assert_eq!(s.list(&k).unwrap(), vec![m]);
}
