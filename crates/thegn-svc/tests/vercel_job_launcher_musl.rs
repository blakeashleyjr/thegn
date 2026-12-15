#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use thegn_svc::vercel::job::LAUNCH_SCRIPT;

fn find_on_path(tool: &str) -> Option<PathBuf> {
    let found = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(tool))
        .find(|path| {
            path.is_file()
                && std::fs::metadata(path)
                    .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
        })?;
    found.canonicalize().ok()
}

#[test]
fn the_musl_fallback_keeps_the_cargo_job_bound() {
    let temp = tempfile::tempdir().expect("create launcher test temp directory");
    let bin = temp.path().join("bin");
    let checkout = temp.path().join("co");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&bin).expect("create isolated PATH directory");
    std::fs::create_dir_all(&checkout).expect("create launcher checkout fixture");

    for tool in ["mkdir", "grep", "env"] {
        let source = find_on_path(tool).unwrap_or_else(|| {
            panic!("required launcher test tool {tool:?} was not executable on the test PATH")
        });
        std::os::unix::fs::symlink(&source, bin.join(tool))
            .unwrap_or_else(|error| panic!("link launcher test tool {source:?}: {error}"));
    }
    for (tool, body) in [
        ("id", "echo 0"),
        ("uname", "echo x86_64"),
        ("rustup", "exit 0"),
        ("cargo", "env"),
    ] {
        let path = bin.join(tool);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n"))
            .unwrap_or_else(|error| panic!("write launcher fixture {path:?}: {error}"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|error| panic!("make launcher fixture {path:?} executable: {error}"));
    }

    let out = std::process::Command::new("/bin/sh")
        .args(["-c", LAUNCH_SCRIPT, "thegn-job"])
        .arg(&checkout)
        .arg(&home)
        .args(["cargo", "test"])
        .env_clear()
        .env("PATH", &bin)
        .env("CARGO_BUILD_JOBS", "3")
        .output()
        .unwrap_or_else(|error| panic!("start isolated launcher process: {error}"));
    assert!(
        out.status.success(),
        "launcher failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let env = String::from_utf8_lossy(&out.stdout);
    assert!(
        env.lines()
            .any(|line| line == "CARGO_BUILD_TARGET=x86_64-unknown-linux-musl"),
        "the musl fallback was not taken: {env}"
    );
    assert!(
        env.lines().any(|line| line == "CARGO_BUILD_JOBS=3"),
        "the musl fallback dropped CARGO_BUILD_JOBS: {env}"
    );
}
