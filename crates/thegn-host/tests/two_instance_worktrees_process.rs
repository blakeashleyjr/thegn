//! Two thegn instances (own database, own state) over one Git repository.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Machine {
    _root: tempfile::TempDir,
    path: PathBuf,
    repo: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let repo = path.join("repo");
        for dir in ["repo", "home", "runtime", "store"] {
            std::fs::create_dir(path.join(dir)).unwrap();
        }
        let machine = Self {
            _root: root,
            path,
            repo,
        };
        machine.git(&["init", "-q", "-b", "main"]);
        machine.git(&["config", "user.email", "t@example.invalid"]);
        machine.git(&["config", "user.name", "t"]);
        machine.git(&["commit", "--allow-empty", "-q", "-m", "init"]);
        // Two established instances: each database exists before its first
        // command, so the test does not depend on first-launch creation.
        for channel in ["stable", "dev"] {
            let state = machine.path.join(channel).join("state/thegn");
            std::fs::create_dir_all(&state).unwrap();
            drop(thegn_core::db::Db::open_at(&state.join("thegn.db")).unwrap());
        }
        machine
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "integration test drives real Git"
    )]
    fn git_output(&self, args: &[&str]) -> Output {
        thegn_core::util::git_cmd(&self.repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn git(&self, args: &[&str]) {
        let output = self.git_output(args);
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    fn has_branch(&self, branch: &str) -> bool {
        self.git_output(&["rev-parse", "--verify", "-q", branch])
            .status
            .success()
    }

    /// Run `thegn` as instance `channel`. Both share one worktree store, the
    /// reported setup.
    #[allow(
        clippy::disallowed_methods,
        reason = "integration test runs the real binary"
    )]
    fn thegn(&self, channel: &str, args: &[&str]) -> Output {
        let own = self.path.join(channel);
        std::fs::create_dir_all(&own).unwrap();
        Command::new(env!("CARGO_BIN_EXE_thegn"))
            .env_clear()
            .current_dir(&self.repo)
            .stdin(Stdio::null())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path.join("home"))
            .env("XDG_CONFIG_HOME", own.join("config"))
            .env("XDG_STATE_HOME", own.join("state"))
            .env("XDG_CACHE_HOME", own.join("cache"))
            .env("XDG_RUNTIME_DIR", self.path.join("runtime"))
            .env("THEGN_DIR", own.join("app"))
            .env("THEGN_CHANNEL", channel)
            .env("THEGN_WORKTREES_DIR", self.path.join("store"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, channel: &str, args: &[&str]) -> String {
        let output = self.thegn(channel, args);
        assert!(output.status.success(), "{channel} {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Create a lane in `channel` and merge its commit into main.
    fn merged_lane(&self, channel: &str, name: &str) -> (PathBuf, String) {
        let created = self.ok(channel, &["wt", "new", name, "--json"]);
        let created: serde_json::Value = serde_json::from_str(&created).unwrap();
        let path = PathBuf::from(created["path"].as_str().unwrap());
        let branch = created["branch"].as_str().unwrap().to_owned();
        let lane = path.to_str().unwrap();
        self.git(&["-C", lane, "commit", "--allow-empty", "-q", "-m", name]);
        self.git(&["merge", "-q", "--no-ff", "-m", "merge", &branch]);
        (path, branch)
    }

    /// Prune, and return one record per worktree followed by the summary.
    fn prune(&self, channel: &str) -> Vec<serde_json::Value> {
        let args = [
            "wt",
            "prune",
            "--merged",
            "--apply",
            "--delete-branch",
            "--json",
        ];
        self.ok(channel, &args)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn removed(records: &[serde_json::Value]) -> u64 {
    let summary = records.last().unwrap();
    assert_eq!(summary["type"], "summary", "{records:?}");
    summary["removed"].as_u64().unwrap()
}

fn kept_reason<'a>(records: &'a [serde_json::Value], path: &Path) -> &'a str {
    records
        .iter()
        .find(|row| row["action"] == "keep" && row["path"].as_str() == path.to_str())
        .and_then(|row| row["reason"].as_str())
        .unwrap_or_else(|| panic!("{} not kept: {records:?}", path.display()))
}

#[test]
fn prune_leaves_the_other_instances_worktree_and_branch() {
    let machine = Machine::new();
    let (stable_lane, stable_branch) = machine.merged_lane("stable", "one");
    let (dev_lane, dev_branch) = machine.merged_lane("dev", "two");
    assert!(stable_branch.starts_with("tg/"), "{stable_branch}");
    assert!(dev_branch.starts_with("tgd/"), "{dev_branch}");

    let report = machine.prune("stable");
    assert_eq!(removed(&report), 1, "{report:?}");
    let reason = kept_reason(&report, &dev_lane);
    assert!(reason.starts_with("owned by dev"), "{reason}");
    assert!(!stable_lane.exists() && !machine.has_branch(&stable_branch));
    assert!(dev_lane.is_dir() && machine.has_branch(&dev_branch));

    // Explicit removal is refused too, and names the way out.
    let lane = dev_lane.to_str().unwrap();
    let refused = machine.thegn("stable", &["wt", "rm", lane, "--yes", "--delete-branch"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("owned by dev"), "{stderr}");
    assert!(stderr.contains("thegn wt claim"), "{stderr}");
    assert!(dev_lane.is_dir() && machine.has_branch(&dev_branch));

    // The owner still prunes its own.
    assert_eq!(removed(&machine.prune("dev")), 1);
    assert!(!dev_lane.exists() && !machine.has_branch(&dev_branch));
}

#[test]
fn claim_moves_a_worktree_between_instances() {
    let machine = Machine::new();
    let (lane, branch) = machine.merged_lane("dev", "handover");
    // Register the repo in stable, then take the lane over.
    machine.merged_lane("stable", "own");
    machine.ok("stable", &["wt", "claim", lane.to_str().unwrap()]);

    let report = machine.prune("dev");
    assert!(kept_reason(&report, &lane).starts_with("owned by stable"));
    assert!(lane.is_dir() && machine.has_branch(&branch));
    assert_eq!(removed(&machine.prune("stable")), 2);
    assert!(!lane.exists());
}
