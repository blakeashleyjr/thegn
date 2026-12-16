//! End-to-end SSH worktree lifecycle through the real CLI and a local fake host.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use thegn_core::testenv::state_env_all;

struct Fixture {
    daemon: OwnedChild,
    _root: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    remote_home: PathBuf,
    log: PathBuf,
    dtach_log: PathBuf,
}

struct OwnedChild(Child);

impl Drop for OwnedChild {
    #[expect(
        clippy::disallowed_methods,
        reason = "fixture owns and reaps its daemon child"
    )]
    fn drop(&mut self) {
        let _killed = self.0.kill();
        let _waited = self.0.wait();
    }
}

impl OwnedChild {
    fn wait_until_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            #[expect(
                clippy::disallowed_methods,
                reason = "fixture polls and reaps its observer child"
            )]
            match self.0.try_wait().expect("poll attached client") {
                Some(status) => return status,
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                None => {
                    let _killed = self.0.kill();
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "fixture reaps timed out observer"
                    )]
                    let status = self.0.wait().expect("reap timed out attach client");
                    panic!("attached client timed out; after kill it exited {status}");
                }
            }
        }
    }
}

impl Fixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("create isolated SSH lifecycle root");
        let root = temp.path().to_path_buf();
        let repo = root.join("repo");
        let bin = root.join("bin");
        let remote_home = root.join("remote-home");
        let remote_bin = root.join("remote-bin");
        for dir in [&repo, &bin, &remote_home, &remote_bin] {
            std::fs::create_dir_all(dir).expect("create fixture directory");
        }
        std::fs::create_dir_all(root.join("runtime")).expect("create fixture runtime directory");
        let log = root.join("ssh-argv.log");
        let dtach_log = root.join("dtach.log");
        let ssh = format!(
            concat!(
                "#!/bin/sh\ni=0\nwhile ! mkdir \"$SSH_LOG.call.$i\" 2>/dev/null; do i=$((i + 1)); done\nprintf '%s\\0' \"$@\" > \"$SSH_LOG.call.$i/argv\"\n",
                "host_seen=0\nfor arg in \"$@\"; do\n",
                "  if [ \"$host_seen\" = 1 ]; then [ \"$arg\" = -- ] && continue; remote=\"${{remote:+$remote }}$arg\"; fi\n",
                "  [ \"$arg\" = example-host ] && host_seen=1\ndone\n",
                "[ \"$host_seen\" = 1 ] || exit 91\n",
                "HOME={remote_home}\nPATH={remote_path}\nDTACH_LOG={dtach_log}\nTMPDIR={remote_tmp}\nexport HOME PATH DTACH_LOG TMPDIR\n",
                "case \"$remote\" in '/bin/sh -lc '* ) body=${{remote#'/bin/sh -lc '}}; eval \"$body\" ;; * ) exec /bin/sh -c \"$remote\" ;; esac\n",
            ),
            remote_home = remote_home.display(),
            remote_path = format!(
                "{}:{}",
                remote_bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
            dtach_log = dtach_log.display(),
            remote_tmp = root.join("remote-tmp").display(),
        );
        let unexpected = "#!/bin/sh\nprintf 'unexpected transfer invocation\\n' >&2\nexit 91\n";
        for (dir, name, contents) in [
            (&bin, "ssh", ssh.as_str()),
            (&bin, "scp", unexpected),
            (&bin, "rsync", unexpected),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, contents).expect("write scripted transport");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make scripted transport executable");
        }
        let dtach = remote_bin.join("dtach");
        std::fs::write(
            &dtach,
            "#!/bin/sh\nsocket=\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -A) socket=$2; shift 2 ;;\n    -r) shift 2 ;;\n    -E|-z) shift ;;\n    *) break ;;\n  esac\ndone\n[ -n \"$socket\" ] || exit 92\nif [ -e \"$socket\" ]; then printf 'reused %s\\n' \"$socket\" >> \"$DTACH_LOG\"; exit 0; fi\nprintf 'created %s\\n' \"$socket\" >> \"$DTACH_LOG\"\nmkdir -p \"$(dirname \"$socket\")\" || exit $?\n: > \"$socket\" || exit $?\nexec \"$@\"\n",
        )
        .expect("write fake dtach");
        std::fs::set_permissions(&dtach, std::fs::Permissions::from_mode(0o755))
            .expect("make fake dtach executable");
        let ps = remote_bin.join("ps");
        std::fs::write(&ps, "#!/bin/sh\nexit 0\n").expect("write bounded process-list shim");
        std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o755))
            .expect("make process-list shim executable");

        let init = git(&repo, &["init", "-b", "main"]);
        assert!(
            init.status.success(),
            "git init: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        std::fs::write(repo.join("README.md"), "ssh lifecycle fixture\n")
            .expect("write repository fixture");
        for args in [
            &["config", "user.name", "Fixture"][..],
            &["config", "user.email", "fixture@example.invalid"][..],
            &["add", "README.md"][..],
            &["commit", "-m", "initial"][..],
        ] {
            let output = git(&repo, args);
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let daemon = OwnedChild(
            Command::new(env!("CARGO_BIN_EXE_thegn"))
                .env_clear()
                .envs(state_env_all(&root))
                .env("XDG_RUNTIME_DIR", root.join("runtime"))
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .current_dir(&repo)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .arg("daemon")
                .spawn()
                .expect("spawn fixture daemon"),
        );
        let fixture = Fixture {
            daemon,
            _root: temp,
            root,
            repo,
            remote_home,
            log,
            dtach_log,
        };
        fixture.wait_daemon();
        fixture
    }
    fn command(&self, args: &[&str]) -> Command {
        let bin = self.root.join("bin");
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .envs(state_env_all(&self.root))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_RUNTIME_DIR", self.root.join("runtime"))
            .env("THEGN_DIR", self.root.join("app"))
            .env("SSH_LOG", &self.log)
            .env("PATH", path)
            .current_dir(&self.repo)
            .stdin(Stdio::null())
            .args(args);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        #[expect(
            clippy::disallowed_methods,
            reason = "process integration test owns the CLI child"
        )]
        let output = self.command(args).output().expect("run real thegn CLI");
        assert!(
            output.status.success(),
            "thegn {args:?} failed ({}):\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    fn lifecycle(&self) -> (String, Vec<Vec<String>>) {
        let _keep_daemon = &self.daemon;
        self.run(&[
            "env",
            "create",
            "ssh-life",
            "--provider",
            "ssh",
            "--ssh-host",
            "example-host",
            "--transport",
            "ssh",
        ]);
        let config = self.root.join(".config/thegn/config.toml");
        let mut document = std::fs::read_to_string(&config)
            .expect("read config created by env create")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse env config");
        document["env"]["ssh-life"]["data"] = toml_edit::value("in_env");
        std::fs::write(&config, document.to_string()).expect("configure SSH env data mode");
        let created = self.run(&["wt", "new", "ssh-lifecycle", "--env", "ssh-life"]);
        let wt = String::from_utf8_lossy(&created.stdout).trim().to_string();
        assert!(
            !wt.is_empty(),
            "wt new must print the created worktree path"
        );

        self.run(&["env", "up", "--worktree", &wt]);
        use std::io::Write;
        let mut config_file = std::fs::OpenOptions::new()
            .append(true)
            .open(&config)
            .expect("open config created by env create");
        config_file
            .write_all(
                b"\n[env.ssh-life.sandbox]\nbackend = \"none\"\n\n[[agents]]\nname = \"fixture-shell\"\ncommand = \"sh\"\n",
            )
            .expect("append fixture shell agent");
        let opened = self.run(&[
            "session",
            "open",
            "--agent",
            "fixture-shell",
            "--worktree",
            &wt,
            "--json",
        ]);
        let session_info: serde_json::Value =
            serde_json::from_slice(&opened.stdout).expect("session open JSON");
        let session = session_info["id"]
            .as_str()
            .expect("opened session id")
            .to_string();
        self.run(&[
            "session",
            "send",
            "--session",
            &session,
            "echo SSH_LIFECYCLE_EXEC",
            "--enter",
        ]);
        let attached = self
            .command(&["session", "attach", "--session", &session])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("reattach to existing session");
        let mut attached = OwnedChild(attached);
        self.wait_remote_marker(&session);
        let reattached = self.run(&[
            "session",
            "open",
            "--agent",
            "fixture-shell",
            "--worktree",
            &wt,
            "--json",
        ]);
        let reattached_info: serde_json::Value =
            serde_json::from_slice(&reattached.stdout).expect("reattached session JSON");
        assert_eq!(reattached_info["id"].as_str(), Some(session.as_str()));
        self.run(&["session", "send", "--session", &session, "git -c user.name=Fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null add README.md && git -c user.name=Fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null commit --allow-empty -m ssh-lifecycle; exit", "--enter"]);
        let _attach_status = attached.wait_until_exit(Duration::from_secs(20));
        assert!(
            _attach_status.success(),
            "reattached client failed: {_attach_status}"
        );
        let remote = self.remote_checkout();
        let remote_head = git(&remote, &["rev-parse", "HEAD"]);
        assert!(remote_head.status.success(), "remote HEAD lookup failed");
        let remote_head = String::from_utf8_lossy(&remote_head.stdout)
            .trim()
            .to_string();
        let initial_head = git(&self.repo, &["rev-parse", "HEAD"]);
        assert_ne!(
            String::from_utf8_lossy(&initial_head.stdout).trim(),
            remote_head
        );
        self.run(&["env", "pull", "--worktree", &wt]);
        let local_head = git(&self.repo, &["rev-parse", "HEAD"]);
        assert_eq!(
            String::from_utf8_lossy(&local_head.stdout).trim(),
            remote_head,
            "env pull must advance the local worktree to the remote commit"
        );

        let commands = self.read_log();
        let seed = commands
            .iter()
            .position(|argv| argv.iter().any(|arg| arg.contains("TG-SEED-OK")));
        let open = commands
            .iter()
            .position(|argv| argv.iter().any(|arg| arg.contains("dtach -A")));
        let pull = commands
            .iter()
            .position(|argv| argv.iter().any(|arg| arg.contains("git bundle")));
        assert!(seed.is_some(), "seed script missing: {commands:?}");
        assert!(open.is_some(), "SSH session open missing: {commands:?}");
        assert!(pull.is_some(), "pull-back missing: {commands:?}");
        assert!(
            seed < open && open < pull,
            "lifecycle order was wrong: {commands:?}"
        );
        assert!(
            commands.iter().all(|argv| {
                argv.iter()
                    .position(|arg| arg == "example-host")
                    .is_some_and(|host| {
                        (host + 1 == argv.len() - 1
                            || (argv.get(host + 1).is_some_and(|arg| arg == "--")
                                && host + 2 == argv.len() - 1))
                            && argv.last().is_some_and(|remote| !remote.is_empty())
                    })
            }),
            "SSH argv must contain host followed by one remote command: {commands:?}"
        );
        (wt, commands)
    }

    fn wait_daemon(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            #[expect(
                clippy::disallowed_methods,
                reason = "readiness probe owns and reaps CLI child"
            )]
            let result = self.command(&["session", "list", "--json"]).output();
            if result.is_ok_and(|output| output.status.success()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "fixture daemon did not become ready"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_remote_marker(&self, id: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            #[expect(
                clippy::disallowed_methods,
                reason = "session readiness probe owns and reaps CLI child"
            )]
            let output = self
                .command(&["session", "snapshot", "--text", id])
                .output();
            if output.is_ok_and(|output| {
                String::from_utf8_lossy(&output.stdout).contains("SSH_LIFECYCLE_EXEC")
            }) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "remote session did not execute marker"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn read_log(&self) -> Vec<Vec<String>> {
        let prefix = format!("{}.call.", self.log.display());
        let mut calls: Vec<_> = std::fs::read_dir(&self.root)
            .expect("read fixture invocation directory")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .collect();
        calls.sort_by_key(|entry| entry.file_name());
        calls
            .into_iter()
            .map(|entry| {
                let bytes = std::fs::read(entry.path().join("argv")).expect("read exact ssh argv");
                let mut args: Vec<_> = bytes.split(|byte| *byte == 0).collect();
                if args.last().is_some_and(|arg| arg.is_empty()) {
                    args.pop();
                }
                args.into_iter()
                    .map(|arg| String::from_utf8_lossy(arg).into_owned())
                    .collect()
            })
            .collect()
    }
    fn remote_checkout(&self) -> PathBuf {
        let base = self.remote_home.join("thegn-worktrees");
        find_git_dir(&base).expect("seeded remote checkout exists")
    }

    fn dtach_calls(&self) -> Vec<(String, String)> {
        std::fs::read_to_string(&self.dtach_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (action, socket) = line.split_once(' ')?;
                Some((action.to_string(), socket.to_string()))
            })
            .collect()
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "fixture owns and reaps the Git setup child"
)]
fn git(repo: &Path, args: &[&str]) -> Output {
    thegn_core::util::git_cmd(repo)
        .args(args)
        .env("HOME", repo.parent().unwrap_or(repo))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG", "/dev/null")
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("run fixture Git command")
}

fn find_git_dir(root: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.join(".git").is_dir() {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_git_dir(&path)
        {
            return Some(found);
        }
    }
    None
}

#[test]
fn ssh_lifecycle_happy_path() {
    let fixture = Fixture::new();
    let (worktree, commands) = fixture.lifecycle();
    let mut rm = fixture.command(&["wt", "rm", &worktree, "--yes"]);
    #[expect(
        clippy::disallowed_methods,
        reason = "process integration test owns the CLI child"
    )]
    let output = rm.output().expect("remove worktree through the real CLI");
    assert!(
        output.status.success(),
        "wt rm failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let commands_after = fixture.read_log();
    assert!(
        commands_after.len() > commands.len(),
        "wt rm must run remote teardown"
    );
    assert!(commands_after.iter().any(|argv| {
        argv.iter()
            .any(|arg| arg.contains("TG-SSH-WORKTREE-REMOVED"))
    }));
    assert!(
        commands_after
            .iter()
            .all(|argv| argv.iter().any(|arg| arg == "example-host"))
    );
}

#[test]
fn ssh_lifecycle_reattach_uses_existing_dtach_socket() {
    let fixture = Fixture::new();
    let (_worktree, _commands) = fixture.lifecycle();
    let calls = fixture.dtach_calls();
    assert_eq!(
        calls.len(),
        2,
        "one initial open and one reattach: {calls:?}"
    );
    assert_eq!(calls[0].0, "created", "first call creates the socket");
    assert_eq!(
        calls[1].0, "reused",
        "second call attaches to the existing socket"
    );
    assert_eq!(
        calls[0].1, calls[1].1,
        "reattach must use the original socket"
    );
    let commands = fixture.read_log();
    let sockets: Vec<&str> = commands
        .iter()
        .flat_map(|argv| argv.iter())
        .filter_map(|arg| arg.split("dtach -A ").nth(1))
        .filter_map(|tail| tail.split_whitespace().next())
        .collect();
    assert!(
        sockets.len() >= 2,
        "expected open and reattach socket references: {commands:?}"
    );
    assert!(
        sockets.iter().all(|socket| *socket == sockets[0]),
        "reattach changed socket: {sockets:?}"
    );
}

#[test]
fn ssh_lifecycle_wt_rm_cleans_remote_dir() {
    let fixture = Fixture::new();
    let (worktree, _commands) = fixture.lifecycle();
    let remote = fixture.remote_checkout();
    assert!(
        remote.join(".git").is_dir(),
        "seeded remote git directory exists"
    );
    let mut output = fixture.command(&["wt", "rm", &worktree, "--yes"]);
    #[expect(
        clippy::disallowed_methods,
        reason = "process integration test owns the CLI child"
    )]
    let result = output
        .output()
        .expect("remove worktree through the real CLI");
    assert!(
        result.status.success(),
        "wt rm failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        !remote.exists(),
        "wt rm must remove the exact seeded checkout {}",
        remote.display()
    );
    assert!(fixture.read_log().iter().any(|argv| {
        argv.iter()
            .any(|arg| arg.contains(&remote.display().to_string()))
    }));
}
