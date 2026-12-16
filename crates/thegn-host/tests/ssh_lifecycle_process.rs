//! End-to-end SSH worktree lifecycle through the real CLI and a local fake host.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use thegn_core::testenv::state_env_all;

struct Fixture {
    _root: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    remote_home: PathBuf,
    log: PathBuf,
    dtach_log: PathBuf,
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
        let log = root.join("ssh-argv.log");
        let dtach_log = root.join("dtach.log");
        let ssh = format!(
            concat!(
                "#!/bin/sh\nprintf '%s\\0' \"$@\" >> \"$SSH_LOG\"\nprintf '\\0' >> \"$SSH_LOG\"\n\n",
                "host_seen=0\nfor arg in \"$@\"; do\n",
                "  if [ \"$host_seen\" = 1 ]; then [ \"$arg\" = -- ] && continue; remote=\"${{remote:+$remote }}$arg\"; fi\n",
                "  [ \"$arg\" = example-host ] && host_seen=1\ndone\n",
                "[ \"$host_seen\" = 1 ] || exit 91\n",
                "HOME={remote_home}\nPATH={remote_bin}:/usr/bin:/bin\nDTACH_LOG={dtach_log}\nexport HOME PATH DTACH_LOG\n",
                "exec /bin/sh -c \"$remote\"\n",
            ),
            remote_home = remote_home.display(),
            remote_bin = remote_bin.display(),
            dtach_log = dtach_log.display(),
        );
        let unexpected = "#!/bin/sh\nprintf '%s\\0' \"$@\" >> \"$SSH_LOG\"\nprintf '\\0' >> \"$SSH_LOG\"\nprintf 'unexpected transfer invocation\\n' >&2\nexit 91\n";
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

        let init = thegn_core::util::git_cmd(&repo)
            .args(["init", "-b", "main"])
            .output()
            .expect("initialize fixture repository");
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
            let output = thegn_core::util::git_cmd(&repo)
                .args(args)
                .output()
                .expect("prepare fixture repository");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Fixture {
            _root: temp,
            root,
            repo,
            remote_home,
            log,
            dtach_log,
        }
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
        #[expect(clippy::disallowed_methods, reason = "process integration test owns the CLI child")]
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
        self.run(&[
            "env",
            "create",
            "ssh-life",
            "--provider",
            "ssh",
            "--ssh-host",
            "example-host",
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
                b"\n[sandbox]\nenabled = false\n\n[[agents]]\nname = \"fixture-shell\"\ncommand = \"sh\"\n",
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
        let reattached_id = reattached_info["id"]
            .as_str()
            .expect("reattached session id");
        self.run(&["session", "close", reattached_id]);
        self.run(&[
            "session",
            "send",
            &session,
            "echo SSH_LIFECYCLE_EXEC",
            "--enter",
        ]);
        let mut attached = self
            .command(&["session", "attach", "--session", &session])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("reattach to existing session");
        std::thread::sleep(std::time::Duration::from_millis(100));
        self.run(&["session", "send", &session, "git -c user.name=Fixture -c user.email=fixture@example.invalid add README.md && git -c user.name=Fixture -c user.email=fixture@example.invalid commit --allow-empty -m ssh-lifecycle; exit", "--enter"]);
        #[expect(clippy::disallowed_methods, reason = "process integration test reaps its attach client")]
        let _attach_status = attached.wait().expect("wait for attached client");
        assert!(
            _attach_status.success(),
            "reattached client failed: {_attach_status}"
        );
        self.run(&["env", "pull", "--worktree", &wt]);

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
    fn read_log(&self) -> Vec<Vec<String>> {
        let bytes = std::fs::read(&self.log).unwrap_or_default();
        let mut records = Vec::new();
        let mut start = 0;
        while let Some(offset) = bytes[start..].windows(2).position(|pair| pair == [0, 0]) {
            let end = start + offset;
            records.push(
                bytes[start..end]
                    .split(|byte| *byte == 0)
                    .filter(|arg| !arg.is_empty())
                    .map(|arg| String::from_utf8_lossy(arg).into_owned())
                    .collect(),
            );
            start = end + 2;
        }
        records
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
    #[expect(clippy::disallowed_methods, reason = "process integration test owns the CLI child")]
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
    #[expect(clippy::disallowed_methods, reason = "process integration test owns the CLI child")]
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
