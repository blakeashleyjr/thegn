//! The server image's secret handoff, run against the real binary: secrets
//! reach thegn, and no `/proc/<pid>/environ` shows them (THE-4634).

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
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
        .args(args);
    instance_environment(&mut command, root);
    command
        .env("THEGN_SEAL_KEY", format!("{sentinel}-seal"))
        .env("SPRITES_TOKEN", format!("{sentinel}-token"));
    command
}

/// The environment, without any secret, of the thegn instance under `root`.
fn instance_environment(command: &mut Command, root: &Path) {
    command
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
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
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

/// Kills and reaps a child when the test ends, also on a failed assertion.
struct Reaped(Child);

impl Drop for Reaped {
    #[expect(
        clippy::disallowed_methods,
        reason = "test teardown reaps the child it spawned"
    )]
    fn drop(&mut self) {
        if self.0.kill().is_ok() {
            drop(self.0.wait());
        }
    }
}

/// A provider credential that arrived through the handoff is the one the
/// provider API receives.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test waits for its helper outside the event loop"
)]
fn a_handed_off_token_authenticates_the_provider_call() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let sentinel = format!("provider-sentinel-{}", std::process::id());
    let api = TcpListener::bind("127.0.0.1:0").unwrap();
    api.set_nonblocking(true).unwrap();
    let mut command = launch(root.path(), &sentinel, &["env", "test", "sprites"]);
    std::fs::write(
        root.path().join("config/thegn/config.toml"),
        format!(
            "[env.sprites]\nplacement = \"provider\"\n\n[env.sprites.provider]\n\
             provider = \"sprites\"\napi_base = \"http://{}\"\napi_key_env = \"SPRITES_TOKEN\"\n",
            api.local_addr().unwrap()
        ),
    )
    .unwrap();
    let mut child = Reaped(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut stream = loop {
        match api.accept() {
            Ok((stream, _)) => break stream,
            Err(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
                assert!(Instant::now() < deadline, "no provider call arrived");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut request = Vec::new();
    let mut chunk = [0; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).unwrap();
        assert!(read > 0, "the request ended before its headers");
        request.extend_from_slice(&chunk[..read]);
    }
    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 14\r\n\
              connection: close\r\n\r\n{\"sprites\":[]}",
        )
        .unwrap();
    drop(stream);
    let request = String::from_utf8_lossy(&request);
    assert!(
        request.contains(&format!("Bearer {sentinel}-token")),
        "the provider call did not carry the handed-off token"
    );
    assert!(child.0.wait().unwrap().success());
}

/// Write an executable `name` into the directory that leads the server's PATH.
fn stand_in(root: &Path, name: &str, script: &str) {
    let path = root.join("bin").join(name);
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The server's Git children inherit its environment, so they show what the
/// server holds there. Scan while one of them is alive.
#[test]
fn a_live_server_child_shows_neither_secret() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let sentinel = format!("server-sentinel-{}", std::process::id());
    let mut server = launch(
        root.path(),
        &sentinel,
        &["serve", "--bind", "127.0.0.1:0", "--no-pair-url"],
    );
    // While `hold` exists, this Git reports its pid and stays alive.
    stand_in(
        root.path(),
        "git",
        "#!/bin/sh\n\
         tries=0\n\
         while [ -e \"$HOME/hold\" ] && [ $tries -lt 200 ]; do\n\
         [ $tries -gt 0 ] || echo $$ >\"$HOME/pid.$$\"\n\
         [ $tries -gt 0 ] || mv \"$HOME/pid.$$\" \"$HOME/git-pid\"\n\
         sleep 0.05\n\
         tries=$((tries + 1))\n\
         done\n\
         echo main\n",
    );
    stand_in(root.path(), "gh", "#!/bin/sh\nexit 1\n");
    let mut path = vec![root.path().join("bin")];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    server.env("PATH", std::env::join_paths(path).unwrap());
    let worktree = root.path().join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    let worktree = worktree.canonicalize().unwrap();
    let worktree = worktree.to_str().unwrap();
    {
        use thegn_core::store::WorkspaceStore as _;
        let db = thegn_core::db::Db::open_at(&root.path().join("state/thegn/thegn.db")).unwrap();
        db.put_worktree("fixture", worktree, worktree, "main", None, None)
            .unwrap();
    }

    let mut server = Reaped(
        server
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // The pipe closes when the server exits, so this ends either way.
    let mut stdout = BufReader::new(server.0.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("listening on ") {
        line.clear();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "the server exited before it listened"
        );
    }

    let hold = root.path().join("hold");
    std::fs::write(&hold, "").unwrap();
    let mut caller = Command::new(env!("CARGO_BIN_EXE_thegn"));
    instance_environment(&mut caller, root.path());
    let params = format!("{{\"worktree\":{worktree:?}}}");
    let _caller = Reaped(
        caller
            .args(["api", "call", "ci.runs", "--params", &params])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let marker = root.path().join("git-pid");
    while !marker.exists() {
        assert!(Instant::now() < deadline, "the server never ran git");
        std::thread::sleep(Duration::from_millis(10));
    }
    let (found, _) = environments_with(&sentinel);
    // Only the server and its children have the stand-in directory on PATH.
    let (server_tree, _) = environments_with(&root.path().join("bin").to_string_lossy());
    let git = std::fs::read_to_string(&marker).unwrap();
    std::fs::remove_file(&hold).unwrap();
    assert!(found.is_empty(), "sentinel visible in pids {found:?}");
    assert!(
        server_tree.contains(&server.0.id().to_string()),
        "the scan read the server"
    );
    assert!(
        server_tree.contains(&git.trim().to_owned()),
        "the scan read the server's live git"
    );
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
