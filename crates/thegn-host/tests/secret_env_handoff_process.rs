//! The server image's secret handoff, run against the real binary: secrets
//! reach thegn, and no `/proc/<pid>/environ` shows them (THE-4634).

#![cfg(target_os = "linux")]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HANDOFF: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../nix/server-secret-handoff.sh"
);

/// `thegn ARGS` started the way the image entrypoint starts it, with a seal key
/// and a provider token in the launcher's environment.
fn launch(root: &Path, sentinel: &str, args: &[&str]) -> Command {
    for name in ["cwd", "config/thegn", "state/thegn", "app", "cache", "run"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    std::fs::write(
        root.join("config/thegn/config.toml"),
        "[secrets]\nkey_source = \"env:THEGN_SEAL_KEY\"\n",
    )
    .unwrap();
    // Matching markers make these three roots one instance.
    for name in ["config/thegn", "state/thegn", "app"] {
        std::fs::write(
            root.join(name).join("instance"),
            "dev 00000000-0000-4000-8000-000000004634\n",
        )
        .unwrap();
    }
    let mut command = Command::new("bash");
    command
        .arg("-c")
        .arg("set -eu; . \"$1\"; shift; thegn_secret_handoff; exec \"$@\"")
        .arg("launcher")
        .arg(HANDOFF)
        .arg(env!("CARGO_BIN_EXE_thegn"))
        .args(args)
        .env_clear()
        .current_dir(root.join("cwd"))
        .env("HOME", root)
        .env("THEGN_DIR", root.join("app"))
        .env("THEGN_CHANNEL", "dev")
        .env("THEGN_INSTANCE", "dev")
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("TMPDIR", root)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("THEGN_SEAL_KEY", format!("{sentinel}-seal"))
        .env("SPRITES_TOKEN", format!("{sentinel}-token"));
    command
}

/// Pids whose environment this uid can read and which contains `needle`, plus
/// the number of environments read.
fn environments_with(needle: &str) -> (Vec<String>, usize) {
    let mut found = Vec::new();
    let mut read = 0;
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(environment) = std::fs::read(entry.path().join("environ")) else {
            continue; // Not a process, already gone, or another uid's.
        };
        read += 1;
        if environment
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
        {
            found.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    (found, read)
}

/// Whether `pid` is thegn and has drained and closed the handoff pipe. The
/// process that wrote the pipe has released its environment by then.
fn adopted_handoff(pid: u32) -> bool {
    let proc = Path::new("/proc").join(pid.to_string());
    let binary = std::fs::canonicalize(env!("CARGO_BIN_EXE_thegn")).unwrap();
    if std::fs::read_link(proc.join("exe")).ok() != Some(binary) {
        return false;
    }
    let environment = std::fs::read(proc.join("environ")).unwrap_or_default();
    let environment = String::from_utf8_lossy(&environment);
    let Some(fd) = environment
        .split('\0')
        .find_map(|entry| entry.strip_prefix("THEGN_ENV_HANDOFF_FD="))
    else {
        return false;
    };
    !std::fs::read_link(proc.join("fd").join(fd))
        .is_ok_and(|target| target.to_string_lossy().starts_with("pipe:"))
}

/// `secret set` waits on stdin after startup, so its environment can be
/// inspected while it runs, and it then seals with the key it was handed.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test waits for its helper outside the event loop"
)]
fn handed_off_secrets_work_and_never_show_in_proc_environ() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let sentinel = format!("handoff-sentinel-{}", std::process::id());
    let mut child = launch(root.path(), &sentinel, &["secret", "set", "fixture"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut adopted = adopted_handoff(child.id());
    while !adopted && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        adopted = adopted_handoff(child.id());
    }
    let (found, read) = environments_with(&sentinel);
    let own = environments_with(&root.path().join("state").to_string_lossy()).0;
    let pid = child.id().to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stored-value")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(found.is_empty(), "sentinel visible in pids {found:?}");
    assert!(adopted, "thegn never took over the handoff");
    assert!(read > 0 && own.contains(&pid), "the scan read thegn itself");

    fn sealed(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    return sealed(&path);
                }
                let bytes = std::fs::read(&path).unwrap_or_default();
                assert!(
                    !bytes.windows(12).any(|window| window == b"stored-value"),
                    "plaintext secret in {}",
                    path.display()
                );
                usize::from(bytes.starts_with(b"\0THEGN-SEAL-V1\0"))
            })
            .sum()
    }
    assert_eq!(sealed(root.path()), 1);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test waits for its short-lived helper outside the event loop"
)]
fn unusable_handoff_descriptor_stops_startup() {
    for value in ["987654", "1", "not-a-number"] {
        let output = Command::new(env!("CARGO_BIN_EXE_thegn"))
            .arg("--version")
            .env("THEGN_ENV_HANDOFF_FD", value)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{value}");
    }
}
