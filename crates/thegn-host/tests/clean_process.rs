#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Fixture {
    _root: tempfile::TempDir,
    path: PathBuf,
}

struct RestoreMode {
    path: PathBuf,
    mode: u32,
    armed: bool,
}

impl RestoreMode {
    fn new(path: &Path, mode: u32) -> Self {
        Self {
            path: path.to_path_buf(),
            mode,
            armed: true,
        }
    }

    fn restore(&mut self) -> std::io::Result<()> {
        fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode))?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for RestoreMode {
    #[allow(
        clippy::disallowed_macros,
        reason = "best-effort fixture teardown reporting"
    )]
    fn drop(&mut self) {
        if self.armed
            && let Err(error) =
                fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode))
        {
            eprintln!("best-effort: failed to restore fixture permissions: {error}");
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_path_buf();
        for name in [
            "cwd",
            "config",
            "state",
            "cache",
            "runtime",
            "local",
            "coreutils-path",
        ] {
            fs::create_dir(path.join(name)).unwrap();
        }
        let coreutils_path = path.join("coreutils-path");
        for name in [
            "cat", "cp", "cut", "date", "dirname", "env", "head", "id", "mkdir", "mv", "printf",
            "pwd", "rm", "sort", "tail", "tee", "touch", "tr", "true", "uname", "wc", "xargs",
        ] {
            if let Some(source) = find_on_path(name) {
                symlink(source, coreutils_path.join(name)).unwrap();
            }
        }
        Self { _root: root, path }
    }

    fn command(&self, args: &[&str], active: Option<&Path>) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .current_dir(self.path.join("cwd"))
            .stdin(Stdio::null())
            .env("THEGN_DIR", self.path.join("app"))
            .env("XDG_CONFIG_HOME", self.path.join("config"))
            .env("XDG_STATE_HOME", self.path.join("state"))
            .env("XDG_CACHE_HOME", self.path.join("cache"))
            .env("XDG_RUNTIME_DIR", self.path.join("runtime"))
            .env("TMPDIR", &self.path)
            .env("APPDATA", self.path.join("config"))
            .env("LOCALAPPDATA", self.path.join("local"))
            .env("PATH", self.path.join("coreutils-path"));
        if let Some(active) = active {
            command.env("THEGN_WORKTREE", active);
        }
        command.args(args);
        command
    }

    fn worktree(&self, name: &str) -> PathBuf {
        let worktree = self.path.join(name);
        fs::create_dir_all(worktree.join("src")).unwrap();
        fs::write(worktree.join("Cargo.toml"), b"[package]\nname='fixture'\n").unwrap();
        fs::write(worktree.join("src/main.rs"), b"fn main() {}\n").unwrap();
        fs::create_dir_all(worktree.join("target/debug")).unwrap();
        fs::write(worktree.join("target/debug/x"), b"build artifact\n").unwrap();
        worktree
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

#[allow(
    clippy::disallowed_methods,
    reason = "integration test runs the real binary"
)]
fn run(fixture: &Fixture, args: &[&str], active: Option<&Path>) -> Output {
    fixture.command(args, active).output().unwrap()
}

#[test]
fn cli_clean_removes_target_and_keeps_the_checkout() {
    let fixture = Fixture::new();
    for (name, args) in [
        ("wt-clean", vec!["wt", "clean"]),
        ("legacy-clean", vec!["clean"]),
    ] {
        let worktree = fixture.worktree(name);
        let mut argv = args;
        argv.extend(["--worktree", worktree.to_str().unwrap(), "--force"]);
        let output = run(&fixture, &argv, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("cleaned "), "{stdout}");
        assert!(stdout.contains("across 1 worktree(s)."), "{stdout}");
        assert!(!worktree.join("target").exists());
        assert!(worktree.join("src/main.rs").is_file());
        assert!(worktree.join("Cargo.toml").is_file());
    }
}

#[test]
fn doctor_reports_missing_local_tools_with_coreutils_only_path_without_panicking() {
    let fixture = Fixture::new();
    let output = run(&fixture, &["doctor"], None);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    assert!(
        output.status.success(),
        "doctor failed: stdout={stdout} stderr={stderr}"
    );
    for tool in [
        "podman",
        "docker",
        "bwrap",
        "systemd-run",
        "ssh",
        "nix",
        "git",
    ] {
        assert!(
            stdout.contains(&format!("{tool:<13} MISSING")),
            "doctor omitted missing {tool}: {stdout}"
        );
    }
    assert!(!combined.contains("panicked at"), "{combined}");
    // The disk-health line names the system bus socket on a machine without
    // D-Bus; that is not a missing tool.
    let leaked = combined
        .lines()
        .filter(|line| !line.contains("udisks2 unavailable"))
        .any(|line| line.contains("No such file or directory"));
    assert!(!leaked, "{combined}");
}

#[test]
fn cli_clean_skips_the_active_worktree() {
    let fixture = Fixture::new();
    let worktree = fixture.worktree("active");
    let output = run(
        &fixture,
        &[
            "wt",
            "clean",
            "--worktree",
            worktree.to_str().unwrap(),
            "--force",
        ],
        Some(&worktree),
    );
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("skip (active worktree)")
    );
    assert!(worktree.join("target").is_dir());
}

#[cfg(unix)]
#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "integration test runs the real binary"
)]
fn cli_clean_keeps_non_utf8_filesystem_path_and_active_guard_lossless() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let fixture = Fixture::new();
    let actual = fixture
        .path
        .join(OsString::from_vec(b"checkout-\xff".to_vec()));
    fs::create_dir_all(actual.join("target/debug")).unwrap();
    fs::write(actual.join("target/debug/artifact"), b"actual artifact").unwrap();
    let link = fixture.path.join("checkout-link");
    symlink(&actual, &link).unwrap();

    let lossy_decoy = PathBuf::from(actual.to_string_lossy().into_owned());
    assert_ne!(lossy_decoy, actual);
    fs::create_dir_all(lossy_decoy.join("target/debug")).unwrap();
    fs::write(lossy_decoy.join("target/debug/artifact"), b"decoy artifact").unwrap();

    let output = run(
        &fixture,
        &[
            "wt",
            "clean",
            "--worktree",
            link.to_str().unwrap(),
            "--force",
        ],
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !actual.join("target").exists(),
        "requested checkout was not cleaned"
    );
    assert!(
        lossy_decoy.join("target").is_dir(),
        "lossy replacement path was touched"
    );

    fs::create_dir_all(actual.join("target/debug")).unwrap();
    fs::write(actual.join("target/debug/artifact"), b"active artifact").unwrap();
    let mut command = fixture.command(
        &[
            "wt",
            "clean",
            "--worktree",
            link.to_str().unwrap(),
            "--force",
        ],
        None,
    );
    command.env("THEGN_WORKTREE", actual.as_os_str());
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("skip (active worktree)"));
    assert!(
        actual.join("target").is_dir(),
        "active checkout was cleaned"
    );
    assert!(
        lossy_decoy.join("target").is_dir(),
        "lossy replacement path was touched"
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn cli_debug_reports_missing_configured_binary_through_public_error_path() {
    let fixture = Fixture::new();
    let config_dir = fixture.path.join("config/thegn");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        "[managed_tools.bugstalker]\npath = \"/missing/build-host-1/bugstalker\"\n",
    )
    .unwrap();
    let output = run(&fixture, &["debug", "run", "program"], None);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to start the configured BugStalker debugger"),
        "{stderr}"
    );
    assert!(
        stderr.contains("[managed_tools.bugstalker].path"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("The command could not complete"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("/missing/build-host-1/bugstalker"),
        "configured path leaked: {stderr}"
    );
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "integration test runs the real binary"
)]
fn cli_diff_stat_file_limits_summary_without_emitting_patch() {
    let fixture = Fixture::new();
    let git = find_on_path("git").expect("git for local repository fixture");
    symlink(&git, fixture.path.join("coreutils-path/git")).unwrap();
    let repo = fixture.path.join("diff-repo");
    fs::create_dir(&repo).unwrap();
    let git_run = |args: &[&str]| {
        let output = Command::new(&git)
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git_run(&["init", "-q", "-b", "main"]);
    git_run(&["config", "user.email", "fixture@example.test"]);
    git_run(&["config", "user.name", "Fixture"]);
    fs::write(repo.join("requested.txt"), "before\n").unwrap();
    fs::write(repo.join("second.txt"), "before\n").unwrap();
    git_run(&["add", "."]);
    git_run(&["commit", "-q", "-m", "base"]);
    fs::write(repo.join("requested.txt"), "after requested\n").unwrap();
    fs::write(repo.join("second.txt"), "after second\n").unwrap();

    let output = run(
        &fixture,
        &[
            "diff",
            "--worktree",
            repo.to_str().unwrap(),
            "--base",
            "main",
            "--stat",
            "--file",
            "requested.txt",
        ],
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("requested.txt"), "{stdout}");
    assert!(!stdout.contains("second.txt"), "{stdout}");
    assert!(
        !stdout.contains("@@"),
        "stat output contains patch hunks: {stdout}"
    );
}

#[test]
fn cli_clean_without_force_declines_on_eof() {
    let fixture = Fixture::new();
    let worktree = fixture.worktree("declined");
    let output = run(
        &fixture,
        &["wt", "clean", "--worktree", worktree.to_str().unwrap()],
        None,
    );
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(&format!("skip: {}", worktree.display())),
        "{stdout}"
    );
    assert!(worktree.join("target").is_dir());
}

#[test]
#[allow(clippy::disallowed_macros, reason = "test skip notice")]
fn cli_clean_reports_a_failed_target_nonzero() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping permission failure case: root can remove mode-restricted files");
        return;
    }
    let fixture = Fixture::new();
    let worktree = fixture.worktree("locked");
    let locked = worktree.join("target/locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("payload"), b"locked\n").unwrap();
    let original_mode = fs::metadata(&locked).unwrap().permissions().mode();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let mut restore_mode = RestoreMode::new(&locked, original_mode);

    let output = run(
        &fixture,
        &[
            "wt",
            "clean",
            "--worktree",
            worktree.to_str().unwrap(),
            "--force",
        ],
        None,
    );
    restore_mode.restore().unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("failed to clean")
    );
    assert!(locked.join("payload").is_file());
}
