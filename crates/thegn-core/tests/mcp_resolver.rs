//! Regression coverage for the in-sandbox thegn resolver written into wired
//! MCP entries: it must only fall back to a private, user-owned, non-symlinked
//! bridge install, and must never execute another user's planted candidate.

#![cfg(unix)]

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use thegn_core::mcp::wire::SANDBOX_RESOLVER;

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn fake_thegn(path: &Path) {
    std::fs::write(path, "#!/bin/sh\necho ran \"$@\"\n").unwrap();
    set_mode(path, 0o755);
}

fn secure_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    set_mode(path, 0o700);
}

/// Create a private bridge root with one digest directory and executable.
fn bridge(root: &Path, digest: &str) -> PathBuf {
    secure_dir(root);
    let dir = root.join(digest);
    secure_dir(&dir);
    let binary = dir.join("thegn");
    fake_thegn(&binary);
    binary
}

/// Run [`SANDBOX_RESOLVER`] with the shared bridge-root pathname substituted,
/// and every `PATH` entry holding a `thegn` dropped so `command -v thegn`
/// finds nothing; returns the exit code and stdout.
fn run_resolver(root: &Path) -> (Option<i32>, String) {
    let quoted = shell_quote(&root.to_string_lossy());
    let script = SANDBOX_RESOLVER.replace("/var/tmp/thegn-bridge", &quoted);
    assert!(
        script.contains(quoted.as_str()),
        "the bridge root must be substitutable"
    );
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::env::split_paths(&path).filter(|dir| !dir.join("thegn").exists()),
    )
    .unwrap();
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", &script, "thegn", "probe"])
        .env("PATH", path)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn sandbox_resolver_runs_only_a_private_owned_non_symlinked_bridge() {
    let tmp = tempfile::tempdir().unwrap();
    // Bytes outside the bridge root that a symlink could point at.
    let planted = tmp.path().join("planted");
    secure_dir(&planted);
    fake_thegn(&planted.join("thegn"));

    // The real install shape resolves and passes the argv through.
    let good = tmp.path().join("good");
    bridge(&good, "abc");
    assert_eq!(run_resolver(&good), (Some(0), "ran probe\n".to_string()));

    // An apostrophe in the root must survive shell quoting.
    let quoted_root = tmp.path().join("apostrophe's-root");
    bridge(&quoted_root, "abc");
    assert_eq!(
        run_resolver(&quoted_root),
        (Some(0), "ran probe\n".to_string())
    );

    // A symlinked bridge root is refused.
    let root_link = tmp.path().join("root-link");
    symlink(&good, &root_link).unwrap();
    assert_eq!(run_resolver(&root_link), (Some(127), String::new()));

    // A symlinked digest directory is refused.
    let dir_link = tmp.path().join("dir-link");
    secure_dir(&dir_link);
    symlink(&planted, dir_link.join("abc")).unwrap();
    assert_eq!(run_resolver(&dir_link), (Some(127), String::new()));

    // A symlinked binary is refused.
    let bin_link = tmp.path().join("bin-link");
    secure_dir(&bin_link);
    secure_dir(&bin_link.join("abc"));
    symlink(planted.join("thegn"), bin_link.join("abc/thegn")).unwrap();
    assert_eq!(run_resolver(&bin_link), (Some(127), String::new()));

    // A group-writable root is refused.
    let open_root = tmp.path().join("open-root");
    bridge(&open_root, "abc");
    set_mode(&open_root, 0o770);
    assert_eq!(run_resolver(&open_root), (Some(127), String::new()));

    // A world-writable digest directory is refused.
    let open_dir = tmp.path().join("open-dir");
    bridge(&open_dir, "abc");
    set_mode(&open_dir.join("abc"), 0o777);
    assert_eq!(run_resolver(&open_dir), (Some(127), String::new()));

    // A world-readable root (not the installer's private 0700) is refused.
    let readable_root = tmp.path().join("readable-root");
    bridge(&readable_root, "abc");
    set_mode(&readable_root, 0o755);
    assert_eq!(run_resolver(&readable_root), (Some(127), String::new()));

    // A group-writable executable is refused.
    let open_exe = tmp.path().join("open-exe");
    let binary = bridge(&open_exe, "abc");
    set_mode(&binary, 0o775);
    assert_eq!(run_resolver(&open_exe), (Some(127), String::new()));

    // A world-writable executable is refused too.
    set_mode(&binary, 0o757);
    assert_eq!(run_resolver(&open_exe), (Some(127), String::new()));

    // No bridge root at all is the clear error, not a crash.
    assert_eq!(
        run_resolver(&tmp.path().join("missing")),
        (Some(127), String::new())
    );
}
