//! SSH environment lifecycle through the real CLI and a scripted local host.

#![cfg(target_os = "linux")]
#![expect(clippy::disallowed_methods, reason = "fixture owns CLI children")]

mod ssh_lifecycle_support;
use ssh_lifecycle_support::{Fixture, has_deletion};

#[test]
fn ssh_lifecycle_happy_path() {
    let fixture = Fixture::new();
    let (wt, before) = fixture.lifecycle();
    let remote_path = fixture.remote_checkout().display().to_string();
    fixture.run(&["wt", "rm", &wt, "--yes"]);
    let calls = fixture.read_log();
    assert!(
        calls.len() > before.len(),
        "wt rm must issue remote teardown"
    );
    assert!(has_deletion(&calls[before.len()..], Some(&remote_path)));
}
#[test]
fn ssh_lifecycle_reattach_uses_existing_dtach_socket() {
    let fixture = Fixture::new();
    fixture.lifecycle();
    let calls = fixture.dtach_calls();
    assert_eq!(calls.len(), 2, "initial open and reattach: {calls:?}");
    assert_eq!(calls[0].0, "created");
    assert_eq!(calls[1].0, "reused");
    assert_eq!(calls[0].1, calls[1].1);
}
#[test]
fn ssh_lifecycle_wt_rm_cleans_remote_dir() {
    let fixture = Fixture::new();
    let (wt, _) = fixture.lifecycle();
    let remote = fixture.remote_checkout();
    assert!(remote.join(".git").is_dir(), "seeded checkout exists");
    let before = fixture.read_log().len();
    fixture.run(&["wt", "rm", &wt, "--yes"]);
    assert!(!remote.exists(), "wt rm must remove {}", remote.display());
    let remote_path = remote.display().to_string();
    let calls = fixture.read_log();
    assert!(has_deletion(&calls[before..], Some(&remote_path)));
}
