//! SSH environment lifecycle through the real CLI and a scripted local host.

#![cfg(target_os = "linux")]
#![expect(clippy::disallowed_methods, reason = "fixture owns CLI children")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use thegn_core::testenv::{git_config_env, state_env_all};
struct Fixture {
    daemon: Child,
    _temp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    remote_home: PathBuf,
    ssh_log: PathBuf,
    dtach_log: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _killed = self.daemon.kill();
        let _waited = self.daemon.wait();
    }
}

impl Fixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("private lifecycle root");
        let root = temp.path().to_path_buf();
        let repo = root.join("repo");
        let bin = root.join("bin");
        let remote_home = root.join("remote-home");
        let remote_bin = root.join("remote-bin");
        let runtime = root.join("runtime");
        let remote_tmp = root.join("remote-tmp");
        for path in [
            &repo,
            &bin,
            &remote_home,
            &remote_bin,
            &runtime,
            &remote_tmp,
        ] {
            std::fs::create_dir_all(path).expect("create fixture directory");
        }
        let ssh_log = root.join("ssh-log");
        let dtach_log = root.join("dtach-log");
        let remote_path = format!(
            "{}:{}",
            remote_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let ssh = format!(
            "#!/bin/sh\ni=0\nwhile ! mkdir \"$SSH_LOG.call.$i\" 2>/dev/null; do i=$((i+1)); done\nprintf '%s\\0' \"$@\" > \"$SSH_LOG.call.$i/argv\"\nhost=0\nfor arg do if [ \"$host\" = 1 ]; then [ \"$arg\" = -- ] || remote=\"${{remote:+$remote }}$arg\"; fi; [ \"$arg\" = example-host ] && host=1; done\n[ \"$host\" = 1 ] || exit 91\nHOME={home}\nPATH={path}\nDTACH_LOG={dtach}\nTMPDIR={tmp}\nexport HOME PATH DTACH_LOG TMPDIR\ncase \"$remote\" in '/bin/sh -lc '*) eval \"${{remote#'/bin/sh -lc '}}\" ;; *) exec /bin/sh -c \"$remote\" ;; esac\n",
            home = remote_home.display(),
            path = remote_path,
            dtach = dtach_log.display(),
            tmp = remote_tmp.display()
        );
        let reject = "#!/bin/sh\necho unexpected transport invocation >&2\nexit 91\n";
        for (dir, name, script) in [
            (&bin, "ssh", ssh.as_str()),
            (&bin, "scp", reject),
            (&bin, "rsync", reject),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, script).expect("write fake transport");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake transport");
        }
        let dtach = remote_bin.join("dtach");
        std::fs::write(&dtach, "#!/bin/sh\nsocket=\nwhile [ $# -gt 0 ]; do case \"$1\" in -A) socket=$2; shift 2 ;; -r) shift 2 ;; -E|-z) shift ;; *) break ;; esac; done\n[ -n \"$socket\" ] || exit 92\nif [ -e \"$socket\" ]; then echo \"reused $socket\" >> \"$DTACH_LOG\"; exit 0; fi\necho \"created $socket\" >> \"$DTACH_LOG\"\nmkdir -p \"$(dirname \"$socket\")\" && : > \"$socket\" || exit $?\nexec \"$@\"\n").expect("write fake dtach");
        std::fs::set_permissions(&dtach, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake dtach");
        let ps = remote_bin.join("ps");
        std::fs::write(&ps, "#!/bin/sh\nexit 0\n").expect("write fake ps");
        std::fs::set_permissions(&ps, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake ps");

        let init = git(&repo, &["init", "-b", "main"]);
        assert!(init.status.success(), "git init: {init:?}");
        std::fs::write(repo.join("README.md"), "SSH lifecycle fixture\n")
            .expect("write fixture file");
        for args in [
            &["config", "user.name", "Fixture"][..],
            &["config", "user.email", "fixture@example.invalid"],
            &["add", "README.md"],
            &["commit", "-m", "initial"],
        ] {
            let out = git(&repo, args);
            assert!(out.status.success(), "git {args:?}: {out:?}");
        }
        let daemon = Self::command_for(&root, &repo, &ssh_log, &["daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()
            .expect("start isolated daemon");
        let fixture = Self {
            daemon,
            _temp: temp,
            root,
            repo,
            remote_home,
            ssh_log,
            dtach_log,
        };
        fixture.wait_ready();
        fixture
    }
    fn command_for(root: &Path, repo: &Path, log: &Path, args: &[&str]) -> Command {
        let bin = root.join("bin");
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .expect("fixture PATH");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_thegn"));
        cmd.env_clear()
            .envs(state_env_all(root))
            .envs(git_config_env(root))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("THEGN_DIR", root.join("app"))
            .env("SSH_LOG", log)
            .env("PATH", path)
            .current_dir(repo)
            .stdin(Stdio::null())
            .args(args);
        cmd
    }
    fn command(&self, args: &[&str]) -> Command {
        Self::command_for(&self.root, &self.repo, &self.ssh_log, args)
    }
    fn run(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().expect("run thegn CLI");
        assert!(out.status.success(), "thegn {args:?} failed: {out:?}");
        out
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
            "--transport",
            "ssh",
        ]);
        let config = self.root.join(".config/thegn/config.toml");
        let mut doc = std::fs::read_to_string(&config)
            .expect("read created config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse config");
        doc["env"]["ssh-life"]["data"] = toml_edit::value("in_env");
        std::fs::write(&config, doc.to_string()).expect("enable in_env seeding");
        let created = self.run(&["wt", "new", "ssh-lifecycle", "--env", "ssh-life"]);
        let wt = String::from_utf8_lossy(&created.stdout).trim().to_owned();
        assert!(!wt.is_empty(), "wt new did not print a path");
        self.run(&["env", "up", "--worktree", &wt]);
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(&config).expect("open config")
            .write_all(b"\n[env.ssh-life.sandbox]\nbackend = \"none\"\n\n[[agents]]\nname = \"fixture-shell\"\ncommand = \"sh\"\n")
            .expect("configure fixture shell");
        let open = self.run(&[
            "session",
            "open",
            "--agent",
            "fixture-shell",
            "--worktree",
            &wt,
            "--json",
        ]);
        let id = session_id(&open.stdout);
        self.run(&[
            "session",
            "send",
            "--session",
            &id,
            "echo SSH_LIFECYCLE_EXEC",
            "--enter",
        ]);
        self.wait_marker(&id);
        let again = self.run(&[
            "session",
            "open",
            "--agent",
            "fixture-shell",
            "--worktree",
            &wt,
            "--json",
        ]);
        assert_eq!(
            session_id(&again.stdout),
            id,
            "open must reattach the existing session"
        );
        self.run(&["session", "send", "--session", &id, "git -c user.name=Fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null add README.md && git -c user.name=Fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null commit --allow-empty -m ssh-lifecycle; exit", "--enter"]);
        let remote = self.remote_checkout();
        let until = Instant::now() + Duration::from_secs(20);
        let initial = git(&self.repo, &["rev-parse", "HEAD"]);
        let initial = String::from_utf8_lossy(&initial.stdout).trim().to_owned();
        loop {
            let head = git(&remote, &["rev-parse", "HEAD"]);
            if head.status.success() && String::from_utf8_lossy(&head.stdout).trim() != initial {
                break;
            }
            assert!(Instant::now() < until, "remote shell did not commit");
            std::thread::sleep(Duration::from_millis(50));
        }
        let remote_head = git(&remote, &["rev-parse", "HEAD"]);
        assert!(
            remote_head.status.success(),
            "read remote HEAD: {remote_head:?}"
        );
        self.run(&["env", "pull", "--worktree", &wt]);
        let local_head = git(&self.repo, &["rev-parse", "HEAD"]);
        assert_eq!(
            local_head.stdout, remote_head.stdout,
            "env pull must fast-forward local HEAD"
        );
        let commands = self.read_log();
        let seed = command_pos(&commands, "TG-SEED-OK");
        let open = command_pos(&commands, "dtach -A");
        let pull = command_pos(&commands, "git bundle");
        assert!(
            seed < open && open < pull,
            "SSH lifecycle order: {commands:?}"
        );
        assert!(commands.iter().all(valid_ssh_argv));
        (wt, commands)
    }
    fn wait_ready(&self) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let ready = self
                .command(&["session", "list", "--json"])
                .output()
                .is_ok_and(|o| o.status.success());
            if ready {
                return;
            }
            assert!(Instant::now() < until, "fixture daemon not ready");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn wait_marker(&self, id: &str) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let found = self
                .command(&["session", "snapshot", "--text", id])
                .output()
                .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("SSH_LIFECYCLE_EXEC"));
            if found {
                return;
            }
            assert!(Instant::now() < until, "remote session marker missing");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn read_log(&self) -> Vec<Vec<String>> {
        let mut calls: Vec<_> = std::fs::read_dir(&self.root)
            .expect("read ssh log dirs")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("ssh-log.call.")
            })
            .collect();
        calls.sort_by_key(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .rsplit('.')
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(u64::MAX)
        });
        calls
            .into_iter()
            .map(|entry| {
                std::fs::read(entry.path().join("argv"))
                    .expect("read ssh argv")
                    .split(|b| *b == 0)
                    .filter(|a| !a.is_empty())
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect()
            })
            .collect()
    }
    fn remote_checkout(&self) -> PathBuf {
        find_git_dir(&self.remote_home.join("thegn-worktrees")).expect("seeded checkout exists")
    }
    fn dtach_calls(&self) -> Vec<(String, String)> {
        std::fs::read_to_string(&self.dtach_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (action, path) = line.split_once(' ')?;
                Some((action.to_owned(), path.to_owned()))
            })
            .collect()
    }
}
fn git(repo: &Path, args: &[&str]) -> Output {
    thegn_core::util::git_cmd(repo)
        .args(args)
        .env("HOME", repo.parent().unwrap_or(repo))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            repo.parent().unwrap_or(repo).join("gitconfig"),
        )
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .output()
        .expect("run fixture git")
}
fn session_id(json: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(json).expect("session JSON")["id"]
        .as_str()
        .expect("session id")
        .to_owned()
}
fn command_pos(commands: &[Vec<String>], marker: &str) -> usize {
    commands
        .iter()
        .position(|argv| argv.iter().any(|arg| arg.contains(marker)))
        .expect("SSH command marker")
}
fn has_marker(commands: &[Vec<String>], marker: &str) -> bool {
    commands.iter().flatten().any(|arg| arg.contains(marker))
}
fn valid_ssh_argv(argv: &[String]) -> bool {
    argv.iter()
        .position(|arg| arg == "example-host")
        .is_some_and(|host| {
            (host + 1 == argv.len() - 1
                || (argv.get(host + 1).is_some_and(|arg| arg == "--")
                    && host + 2 == argv.len() - 1))
                && argv.last().is_some_and(|remote| !remote.is_empty())
        })
}
fn find_git_dir(root: &Path) -> Option<PathBuf> {
    for entry in std::fs::read_dir(root).ok()?.flatten() {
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
    let (wt, before) = fixture.lifecycle();
    fixture.run(&["wt", "rm", &wt, "--yes"]);
    let calls = fixture.read_log();
    assert!(
        calls.len() > before.len(),
        "wt rm must issue remote teardown"
    );
    assert!(has_marker(&calls, "TG-SSH-WORKTREE-REMOVED"));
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
    fixture.run(&["wt", "rm", &wt, "--yes"]);
    assert!(!remote.exists(), "wt rm must remove {}", remote.display());
    assert!(has_marker(
        &fixture.read_log(),
        &remote.display().to_string()
    ));
}
