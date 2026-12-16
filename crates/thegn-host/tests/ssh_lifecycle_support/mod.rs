use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use thegn_core::testenv::{git_config_env, state_env_all};
pub(super) struct Fixture {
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
    pub(super) fn new() -> Self {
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
        let ssh_body = "i=0\nwhile ! mkdir \"$SSH_LOG.call.$i\" 2>/dev/null; do i=$((i+1)); done\nprintf '%s\\0' \"$@\" > \"$SSH_LOG.call.$i/argv\"\nhost=0\nfor arg do if [ \"$host\" = 1 ]; then [ \"$arg\" = -- ] || remote=\"${remote:+$remote }$arg\"; fi; [ \"$arg\" = example-host ] && host=1; done\n[ \"$host\" = 1 ] || exit 91\nHOME=$SSH_REMOTE_HOME\nPATH=$SSH_REMOTE_PATH\nDTACH_LOG=$SSH_DTACH_LOG\nTMPDIR=$SSH_REMOTE_TMP\nexport HOME PATH DTACH_LOG TMPDIR\neval \"$remote\"\n";
        let remote_path = std::env::join_paths(std::iter::once(remote_bin.clone()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .expect("remote fixture PATH");
        // Pane launches start from a curated environment, so the fake
        // transport carries its fixture paths itself rather than reading
        // variables the CLI set (an interactive session never sees them).
        let preamble: String = [
            ("SSH_LOG", ssh_log.as_os_str()),
            ("SSH_REMOTE_HOME", remote_home.as_os_str()),
            ("SSH_REMOTE_PATH", remote_path.as_os_str()),
            ("SSH_DTACH_LOG", dtach_log.as_os_str()),
            ("SSH_REMOTE_TMP", remote_tmp.as_os_str()),
        ]
        .iter()
        .map(|(key, value)| format!("{key}={}\n", sh_quote(&value.to_string_lossy())))
        .collect();
        let ssh = format!("#!/bin/sh\n{preamble}{ssh_body}");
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
        std::fs::write(&dtach, "#!/bin/sh\nsocket=\nwhile [ $# -gt 0 ]; do case \"$1\" in -A) socket=$2; shift 2 ;; -r) shift 2 ;; -E|-z) shift ;; *) break ;; esac; done\n[ -n \"$socket\" ] || exit 92\nif [ -e \"$socket\" ]; then echo \"reused $socket\" >> \"$DTACH_LOG\"; exec \"$@\"; fi\necho \"created $socket\" >> \"$DTACH_LOG\"\nmkdir -p \"$(dirname \"$socket\")\" && : > \"$socket\" || exit $?\nexec \"$@\"\n").expect("write fake dtach");
        std::fs::set_permissions(dtach, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake dtach");
        let ps = remote_bin.join("ps");
        std::fs::write(&ps, "#!/bin/sh\nexit 0\n").expect("write fake ps");
        std::fs::set_permissions(ps, std::fs::Permissions::from_mode(0o755))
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
        let daemon = Self::command_for(&root, &repo, &["daemon"])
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
    fn command_for(root: &Path, repo: &Path, args: &[&str]) -> Command {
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
            .env("PATH", path)
            .current_dir(repo)
            .stdin(Stdio::null())
            .args(args);
        cmd
    }
    fn command(&self, args: &[&str]) -> Command {
        Self::command_for(&self.root, &self.repo, args)
    }
    pub(super) fn run(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().expect("run thegn CLI");
        assert!(out.status.success(), "thegn {args:?} failed: {out:?}");
        out
    }
    fn send(&self, id: &str, command: &str) {
        self.run(&["session", "send", "--session", id, command, "--enter"]);
    }
    fn open_session(&self, worktree: &str) -> String {
        session_id(
            &self
                .run(&[
                    "session",
                    "open",
                    "--agent",
                    "fixture-shell",
                    "--worktree",
                    worktree,
                    "--json",
                ])
                .stdout,
        )
    }
    pub(super) fn lifecycle(&self) -> (String, Vec<Vec<String>>) {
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
        std::fs::OpenOptions::new()
            .append(true)
            .open(&config)
            .expect("open config")
            .write_all(
                b"\n[env.ssh-life.sandbox]\nbackend = \"none\"\n\n[[agents]]\nname = \"fixture-shell\"\ncommand = \"sh\"\n",
            )
            .expect("configure fixture shell");
        let id = self.open_session(&wt);
        self.send(&id, "printf '\\123\\123\\110\\137\\114\\111\\106\\105\\103\\131\\103\\114\\105\\137\\105\\130\\105\\103'");
        self.wait_marker(&id, "SSH_LIFECYCLE_EXEC");
        let reattached_id = self.open_session(&wt);
        self.send(
            &reattached_id,
            "printf '\\122\\105\\101\\124\\124\\101\\103\\110\\137\\117\\113'",
        );
        self.wait_marker(&reattached_id, "REATTACH_OK");
        self.send(&reattached_id, "git -c user.name=Fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null add README.md && git -c user.name=Fixture -c user.email=fixture@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null commit --allow-empty -m ssh-lifecycle; exit");
        let remote = self.remote_checkout();
        let until = Instant::now() + Duration::from_secs(20);
        let initial = git_head(&self.repo).expect("main HEAD");
        loop {
            if git_head(&remote)
                .as_deref()
                .is_some_and(|head| head != initial.as_str())
            {
                break;
            }
            assert!(Instant::now() < until, "remote shell did not commit");
            std::thread::sleep(Duration::from_millis(50));
        }
        let remote_head = git_head(&remote).expect("remote HEAD");
        let linked_initial = git_head(Path::new(&wt)).expect("linked worktree HEAD");
        self.run(&["env", "pull", "--worktree", &wt]);
        assert_eq!(
            git_head(Path::new(&wt)).as_deref(),
            Some(remote_head.as_str())
        );
        assert_ne!(linked_initial, remote_head);
        assert_eq!(git_head(&self.repo).as_deref(), Some(initial.as_str()));
        let commands = self.read_log();
        let seed = command_pos(&commands, "TG-SEED-OK");
        let open = command_pos(&commands, "dtach -A");
        let pull = command_pos(&commands, "git bundle");
        assert!(
            seed < open && open < pull,
            "SSH lifecycle order: {commands:?}"
        );
        assert_ssh_phases(&commands, seed, open, pull);
        (wt, commands)
    }
    fn wait_ready(&self) {
        wait_until(
            || {
                self.command(&["session", "list", "--json"])
                    .output()
                    .is_ok_and(|o| o.status.success())
            },
            "fixture daemon not ready",
        );
    }
    fn wait_marker(&self, id: &str, marker: &str) {
        wait_until(
            || {
                self.command(&["session", "snapshot", "--text", id])
                    .output()
                    .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(marker))
            },
            "remote session marker missing",
        );
    }
    pub(super) fn read_log(&self) -> Vec<Vec<String>> {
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
                let mut argv: Vec<String> = std::fs::read(entry.path().join("argv"))
                    .expect("read ssh argv")
                    .split(|b| *b == 0)
                    .filter(|a| !a.is_empty())
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect();
                if let Some(remote) = argv.last_mut() {
                    *remote = decode_remote_command(remote);
                }
                argv
            })
            .collect()
    }
    pub(super) fn remote_checkout(&self) -> PathBuf {
        find_git_dir(&self.remote_home.join("thegn-worktrees")).expect("seeded checkout exists")
    }
    pub(super) fn dtach_calls(&self) -> Vec<(String, String)> {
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
fn wait_until(mut condition: impl FnMut() -> bool, message: &str) {
    let until = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < until, "{message}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
fn git(repo: &Path, args: &[&str]) -> Output {
    thegn_core::util::git_cmd(repo)
        .args(args)
        .env("HOME", repo.parent().unwrap_or(repo))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_TEMPLATE_DIR")
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env(
            "GIT_CONFIG_GLOBAL",
            repo.parent().unwrap_or(repo).join("gitconfig"),
        )
        .output()
        .expect("run fixture git")
}
fn git_head(repo: &Path) -> Option<String> {
    let output = git(repo, &["rev-parse", "HEAD"]);
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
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
fn valid_ssh_argv(argv: &[String]) -> bool {
    let Some(host) = argv.iter().position(|arg| arg == "example-host") else {
        return false;
    };
    (host + 1 == argv.len() - 1
        || (argv.get(host + 1).is_some_and(|arg| arg == "--") && host + 2 == argv.len() - 1))
        && argv.last().is_some_and(|remote| !remote.is_empty())
}
fn assert_ssh_phases(commands: &[Vec<String>], seed: usize, open: usize, pull: usize) {
    assert!(commands.iter().all(|argv| {
        let Some(host) = argv.iter().position(|arg| arg == "example-host") else {
            return false;
        };
        let tty = argv.iter().any(|arg| arg.contains("dtach -A"));
        valid_ssh_argv(argv)
            && argv[..host].iter().any(|arg| arg == "-t") == tty
            && has_option(argv, "BatchMode=yes") != tty
    }));
    for (index, marker) in [
        (seed, "TG-SEED-OK"),
        (open, "dtach -A"),
        (pull, "git bundle"),
    ] {
        assert!(commands[index].iter().any(|arg| arg.contains(marker)));
    }
}
fn has_option(argv: &[String], value: &str) -> bool {
    argv.windows(2)
        .any(|pair| pair[0] == "-o" && pair[1] == value)
}
pub(super) fn has_deletion(calls: &[Vec<String>], path: Option<&str>) -> bool {
    calls.iter().any(|argv| {
        valid_ssh_argv(argv)
            && has_option(argv, "BatchMode=yes")
            && argv.last().is_some_and(|cmd| {
                cmd.contains("rm -rf --") && path.is_none_or(|path| cmd.contains(path))
            })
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
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Remote commands travel base64-wrapped (`ssh_remote_command`) so a login
/// shell cannot reparse them; unwrap every layer so assertions see the script.
fn decode_remote_command(remote: &str) -> String {
    use base64::Engine as _;
    const MARK: &str = "decoded=$(printf %s ";
    let mut text = remote.to_owned();
    while let Some(start) = text.find(MARK) {
        let payload: String = text[start + MARK.len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            .collect();
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&payload) else {
            break;
        };
        text = String::from_utf8_lossy(&bytes).into_owned();
    }
    text
}
