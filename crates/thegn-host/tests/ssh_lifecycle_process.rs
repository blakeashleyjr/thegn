//! Exercise the SSH placement lifecycle through the real CLI and pane daemon.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use thegn_core::testenv::state_env_all;

const SSH_HOST: &str = "ssh-lifecycle.invalid";
const TRANSPORT_SHIM: &str = r#"#!/bin/sh
set -eu
root=${0%/bin/*}
name=${0##*/}
sep=$(printf '\037')
record=$name
target=
for arg do
    record="$record$sep$arg"
    if [ "$arg" = ssh-lifecycle.invalid ]; then target=$arg; fi
    remote=$arg
done
printf '%s\036' "$record" >> "$root/transport.log"
if [ "$name" != ssh ] || [ "${1:-}" != -o ] || [ -z "$target" ]; then
    printf 'unexpected transport invocation: %s\n' "$record" >&2
    exit 64
fi
export HOME="$root/remote-home"
unset XDG_RUNTIME_DIR
# Model an SSH host without container runtimes or live processes.
case "$remote" in
    *'__TG_MISS__'*) printf '%s' __TG_MISS__; exit 0 ;;
    *'tmpdir=$(mktemp -d'*'ps -ww -axo pid=,ppid=,command='*)
        cat "$root/process-table.txt" > "$root/reaper-process-table.log"
        exit 0
        ;;
esac
# Model the remote /tmp under the fixture and bypass the test host's login profiles.
remote=$(printf '%s' "$remote" | sed "s|/tmp/tg-parity-|$root/tg-parity-|g")
case "$remote" in
    *'dtach -A'*)
        # Interactive placement wraps the session-open script as one shell-joined
        # `/bin/sh -lc <script>` argument after `ssh -t host --`.
        eval "set -- $remote"
        [ "$#" -ge 3 ] && [ "$1" = /bin/sh ] && [ "$2" = -lc ] || exit 65
        exec /bin/sh -c "$3"
        ;;
    '/bin/sh -lc '*) exec /bin/sh -c "/bin/sh -c ${remote#'/bin/sh -lc '}" ;;
    *) exec /bin/sh -c "$remote" ;;
esac
"#;

const DTACH_SHIM: &str = r#"#!/bin/sh
set -eu
[ "$1 $3 $4 $5 $6 $7 $8" = '-A -E -z -r winch /bin/sh -lc' ] || exit 64
socket=$2
log=${0%/bin/*}/dtach.log
# Leave a stand-in for the remote socket when the test client disconnects.
if [ -f "$socket" ]; then
    live="$socket.live"
    [ -f "$live" ] || { printf 'stale socket\t%s\n' "$socket" >&2; exit 66; }
    pid=$(cat "$live")
    kill -0 "$pid" 2>/dev/null || { printf 'dead session\t%s\n' "$socket" >&2; exit 67; }
    printf 'existing\t%s\n' "$socket" >> "$log"
    : > "$socket.attached"
    while kill -0 "$pid" 2>/dev/null; do sleep 0.02; done
    exit 0
fi
touch "$socket"
printf 'created\t%s\n' "$socket" >> "$log"
shift 8
live="$socket.live"
attached="$socket.attached"
(
    while [ ! -f "$attached" ]; do sleep 0.02; done
    /bin/sh -c "$@"
    rm -f "$live"
) </dev/null >/dev/null 2>&1 &
printf '%s\n' "$!" > "$live"
exit 0
"#;

struct Fixture {
    root: tempfile::TempDir,
    repo: PathBuf,
    remote_home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // Keep the daemon socket within the macOS Unix socket path limit.
        let root = tempfile::Builder::new()
            .prefix("tgssh")
            .tempdir_in("/tmp")
            .expect("create short isolated root");
        let fixture = Self {
            repo: root.path().join("repo"),
            remote_home: root.path().join("remote-home"),
            root,
        };
        let root = fixture.root.path();
        for dir in ["repo", "worktrees", "bin", "runtime", ".config/thegn"] {
            fs::create_dir_all(root.join(dir)).expect("create fixture directory");
        }
        fs::create_dir(&fixture.remote_home).expect("create remote home");
        let bin = root.join("bin");
        for name in ["ssh", "scp", "rsync"] {
            write_executable(&bin.join(name), TRANSPORT_SHIM);
        }
        write_executable(&bin.join("dtach"), DTACH_SHIM);
        fs::write(root.join("process-table.txt"), "424242 1 /usr/bin/sleep 1\n")
            .expect("write modeled remote process table");
        let agent = bin.join("lifecycle-agent");
        write_executable(
            &agent,
            "#!/bin/sh\nset -eu\ntest -f seed.txt\nprintf 'executed\\n' >> .git/thegn-executed\n",
        );
        fixture.git(&fixture.repo, &["init", "-q", "-b", "main"]);
        fs::write(fixture.repo.join("seed.txt"), "seed\n").expect("write seed file");
        fixture.git(&fixture.repo, &["add", "seed.txt"]);
        fixture.git(&fixture.repo, &["commit", "-qm", "seed"]);
        let config_path = root.join(".config/thegn/config.toml");
        fs::write(
            &config_path,
            format!(
                "worktrees_dir = {:?}\n[[agents]]\nname = \"lifecycle\"\ncommand = {:?}\n",
                root.join("worktrees").display().to_string(),
                agent.display().to_string(),
            ),
        )
        .expect("write fixture config");
        fixture.run(&[
            "env",
            "create",
            "remote",
            "--provider",
            "ssh",
            "--ssh-host",
            SSH_HOST,
        ]);
        let mut config = fs::read_to_string(&config_path)
            .expect("read fixture config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse fixture config");
        config["env"]["remote"]["data"] = toml_edit::value("in_env");
        config["env"]["remote"]["sandbox"] = toml_edit::table();
        config["env"]["remote"]["sandbox"]["backend"] = toml_edit::value("none");
        fs::write(config_path, config.to_string()).expect("configure SSH data and backend");
        fixture
    }

    fn command(&self, program: &str) -> Command {
        let root = self.root.path();
        let mut paths = vec![root.join("bin")];
        if let Some(path) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&path));
        }
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(state_env_all(root))
            .env("PATH", std::env::join_paths(paths).expect("fixture PATH"))
            .env("TMPDIR", root)
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_AUTHOR_NAME", "SSH Lifecycle")
            .env("GIT_AUTHOR_EMAIL", "lifecycle@example.invalid")
            .env("GIT_COMMITTER_NAME", "SSH Lifecycle")
            .env("GIT_COMMITTER_EMAIL", "lifecycle@example.invalid")
            .stdin(Stdio::null())
            .current_dir(&self.repo);
        command
    }
    fn cli(&self) -> Command {
        self.command(env!("CARGO_BIN_EXE_thegn"))
    }
    fn run(&self, args: &[&str]) -> Output {
        checked(self.cli().args(args))
    }
    fn git(&self, cwd: &Path, args: &[&str]) -> Output {
        checked(self.command("git").current_dir(cwd).args(args))
    }
    fn seeded_worktree(&self) -> (PathBuf, PathBuf) {
        let output = self.run(&[
            "wt",
            "new",
            "lane",
            "--env",
            "remote",
            "--exact-branch",
            "--json",
        ]);
        let value = json(&output);
        let worktree = PathBuf::from(value["path"].as_str().expect("created worktree path"));
        self.run(&["env", "up", "--worktree", worktree.to_str().unwrap()]);
        let remote = self
            .remote_home
            .join("thegn-worktrees/repo")
            .join(worktree.file_name().unwrap());
        assert_eq!(
            fs::read_to_string(remote.join("seed.txt")).expect("seeded checkout"),
            "seed\n"
        );
        (worktree, remote)
    }
    fn start_daemon(&self) -> Daemon {
        let child = self
            .cli()
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn isolated pane daemon");
        let daemon = Daemon(child);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let probe = capture(self.cli().args(["session", "list", "--json"]));
            if probe.status.success() {
                return daemon;
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not become ready: {}",
                String::from_utf8_lossy(&probe.stderr)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn open_and_wait(&self, worktree: &Path) {
        let wt = worktree.to_str().unwrap();
        let opened = self.run(&[
            "session",
            "open",
            "--agent",
            "lifecycle",
            "--worktree",
            wt,
            "--json",
        ]);
        let value = json(&opened);
        let id = value["id"].as_str().expect("opened session id");
        let outcome = json(&self.run(&["session", "wait", id, "--timeout", "30000", "--json"]));
        let exit_code = outcome["exit_code"].as_i64();
        assert_eq!(exit_code, Some(0), "session {id}: {outcome}");
    }
    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.root.path().join(name))
            .unwrap_or_else(|e| panic!("read {name}: {e}"))
    }
    fn remove(&self, local: &Path, remote: &Path) -> String {
        self.run(&["wt", "rm", local.to_str().unwrap(), "--yes"]);
        assert!(!local.exists(), "local worktree remains after wt rm");
        assert!(!remote.exists(), "remote checkout remains after wt rm");
        let log = self.log("transport.log");
        let purge = format!("rm -rf {}", remote.display());
        assert!(log.contains(&purge), "missing SSH purge: {purge}");
        log
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    #[expect(clippy::disallowed_methods, reason = "reap the owned pane daemon")]
    fn drop(&mut self) {
        let _kill = self.0.kill();
        let _status = self.0.wait();
    }
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write fixture executable");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .expect("set fixture executable permissions");
}

#[expect(
    clippy::disallowed_methods,
    reason = "run and reap the process fixture's child"
)]
fn capture(command: &mut Command) -> Output {
    command
        .output()
        .unwrap_or_else(|e| panic!("run {command:?}: {e}"))
}

fn checked(command: &mut Command) -> Output {
    let output = capture(command);
    assert!(
        output.status.success(),
        "{command:?} failed ({})\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("valid CLI JSON")
}

#[test]
fn ssh_lifecycle_happy_path() {
    let fixture = Fixture::new();
    let (local, remote) = fixture.seeded_worktree();
    let _daemon = fixture.start_daemon();
    fixture.open_and_wait(&local);
    fixture.open_and_wait(&local);
    assert_eq!(
        fs::read_to_string(remote.join(".git/thegn-executed")).expect("agent ran remotely"),
        "executed\n",
    );

    fs::write(remote.join("remote.txt"), "remote commit\n").expect("write remote change");
    fixture.git(&remote, &["add", "remote.txt"]);
    fixture.git(&remote, &["commit", "-qm", "remote change"]);
    fixture.run(&["env", "pull", "--worktree", local.to_str().unwrap()]);
    assert_eq!(
        fixture.git(&local, &["rev-parse", "HEAD"]).stdout,
        fixture.git(&remote, &["rev-parse", "HEAD"]).stdout,
    );
    let log = fixture.remove(&local, &remote);
    assert_eq!(
        fixture.log("reaper-process-table.log"),
        "424242 1 /usr/bin/sleep 1\n",
    );
    let calls: Vec<Vec<_>> = log
        .split_terminator('\x1e')
        .map(|record| record.split('\x1f').collect())
        .collect();
    let scripts: Vec<_> = calls
        .iter()
        .map(|argv| match argv.as_slice() {
            ["ssh", "-o", options @ .., "-t", SSH_HOST, "--", script] => {
                assert!(!options.contains(&"BatchMode=yes"), "{argv:?}");
                assert!(script.starts_with("/bin/sh -lc "), "{argv:?}");
                (true, *script)
            }
            ["ssh", "-o", "BatchMode=yes", .., SSH_HOST, "--", script]
            | ["ssh", "-o", "BatchMode=yes", .., SSH_HOST, script] => (false, *script),
            _ => panic!("unexpected SSH argv: {argv:?}"),
        })
        .collect();
    let mut scripts = scripts.into_iter();
    let purge = format!("rm -rf {}", remote.display());
    for (tty, marker) in [
        (false, r#"printf %s "$HOME""#),
        (false, "seed.bundle"),
        (false, "TG-SEED-OK"),
        (true, "dtach -A"),
        (true, "dtach -A"),
        (false, "TG-PULL-BUNDLE"),
        (false, "cat -- /tmp/tg-parity-"),
        (false, "ps -ww -axo pid="),
        (false, &purge),
    ] {
        assert!(
            scripts.any(|(interactive, script)| tty == interactive && script.contains(marker)),
            "missing or out of order: {marker}\n{calls:#?}"
        );
    }
}

#[test]
fn ssh_lifecycle_reattach_uses_existing_dtach_socket() {
    let fixture = Fixture::new();
    let (local, remote) = fixture.seeded_worktree();
    let _daemon = fixture.start_daemon();
    fixture.open_and_wait(&local);
    fixture.open_and_wait(&local);

    let log = fixture.log("dtach.log");
    let first = log.lines().next().expect("first dtach invocation");
    let socket = first
        .strip_prefix("created\t")
        .expect("first attach creates socket");
    assert!(Path::new(socket).starts_with(fixture.remote_home.join(".cache/thegn/dtach")));
    assert_eq!(log, format!("created\t{socket}\nexisting\t{socket}\n"));
    assert_eq!(
        fs::read_to_string(remote.join(".git/thegn-executed")).expect("agent execution log"),
        "executed\n",
    );
}

#[test]
fn ssh_lifecycle_wt_rm_cleans_remote_dir() {
    let fixture = Fixture::new();
    let (local, remote) = fixture.seeded_worktree();
    let _log = fixture.remove(&local, &remote);
}
