#![cfg(unix)]

use std::io::Write as _;

use thegn_core::paste_drop::remote_drop_script;

/// A failed owner-only permission gate must stop before writing or reporting
/// the remote image path.
#[test]
fn remote_script_refuses_to_write_when_the_dir_cannot_be_restricted() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("drop");
    std::fs::create_dir(&dir).unwrap();
    let script = remote_drop_script(dir.to_str().unwrap(), "img-1-ab.png", 24, 3);
    // Shadow `chmod` with one that fails, as it does on a dir we do not own.
    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("chmod() {{ return 1; }}; {script}"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success(), "the drop must fail");
    assert!(output.stdout.is_empty(), "no path may be reported");
    assert!(!dir.join("img-1-ab.png").exists(), "nothing may be written");
}

/// The happy path still writes stdin to the file and prints its path.
#[test]
fn remote_script_writes_stdin_and_prints_the_path() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("drop");
    let script = remote_drop_script(dir.to_str().unwrap(), "img-1-ab.png", 24, 3);
    let mut child = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"png").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let path = dir.join("img-1-ab.png");
    let stdout = &output.stdout;
    assert!(
        stdout.len() >= 2 && stdout[0] == 0 && stdout[stdout.len() - 1] == 0,
        "path must be NUL-framed: {stdout:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&stdout[1..stdout.len() - 1]),
        path.to_str().unwrap()
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"png");
}
