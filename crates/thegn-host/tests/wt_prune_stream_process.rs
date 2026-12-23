//! `thegn wt prune --json` as a process: the NDJSON stream, what survives a
//! kill, and the time a large repository takes (THE-4069).
#![cfg(unix)]
#![expect(
    clippy::disallowed_methods,
    reason = "process integration tests invoke and reap isolated CLI children"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use thegn_core::store::WorkspaceStore as _;

/// How lane `index` relates to `main`, cycling through every class.
const CLASSES: [&str; 5] = [
    "ancestor",
    "patch-equivalent",
    "contained",
    "unique",
    "unique",
];

struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
}

impl Fixture {
    fn repo(&self) -> PathBuf {
        self.base.join("repo")
    }

    fn lane(&self, index: usize) -> PathBuf {
        self.base.join(format!("lanes/l{index}"))
    }

    /// A registered repository with `lanes` clean lane worktrees. Worktree
    /// metadata is written directly: `git worktree add` rereads every existing
    /// worktree, which is quadratic for the large fixture.
    fn new(lanes: usize) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let fixture = Self { _temp: temp, base };
        let repo = fixture.repo();
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"], "");
        git(
            &repo,
            &["fast-import", "--quiet"],
            &lane_history(lanes).stream,
        );
        git(&repo, &["reset", "-q", "--hard"], "");
        for index in 0..lanes {
            let lane = fixture.lane(index);
            let admin = repo.join(format!(".git/worktrees/l{index}"));
            std::fs::create_dir_all(&lane).unwrap();
            std::fs::create_dir_all(&admin).unwrap();
            let write = |path: PathBuf, text: String| std::fs::write(path, text).unwrap();
            write(lane.join(".git"), format!("gitdir: {}\n", admin.display()));
            write(admin.join("HEAD"), format!("ref: refs/heads/tg/l{index}\n"));
            write(admin.join("commondir"), "../..\n".into());
            write(
                admin.join("gitdir"),
                format!("{}\n", lane.join(".git").display()),
            );
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if index >= lanes {
                            break;
                        }
                        git(&fixture.lane(index), &["reset", "-q", "--hard"], "");
                    }
                });
            }
        });
        let db = thegn_core::db::Db::open_at(&fixture.base.join("state/thegn/thegn.db")).unwrap();
        db.put_workspace(repo.to_str().unwrap(), "repo", "repo")
            .unwrap();
        fixture
    }

    fn prune(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("THEGN_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(self.repo())
            .env("HOME", self.base.join("home"))
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env("THEGN_NO_MIGRATE", "1")
            .args(["wt", "prune", "--target", "main", "--json"])
            .args(args);
        command
    }

    fn rows(&self, args: &[&str]) -> Vec<Value> {
        let output = self.prune(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn git(dir: &Path, args: &[&str], input: &str) {
    let mut child = thegn_core::util::git_cmd(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "git {args:?}");
}

/// A `git fast-import` stream under construction.
#[derive(Default)]
struct History {
    stream: String,
    commits: usize,
}

impl History {
    fn commit(&mut self, branch: &str, parents: &[usize], files: &[(String, String)]) -> usize {
        self.commits += 1;
        let mark = self.commits;
        self.stream.push_str(&format!(
            "commit refs/heads/{branch}\nmark :{mark}\n\
             committer t <t@example.invalid> {} +0000\ndata 0\n",
            1_700_000_000 + mark
        ));
        for (index, parent) in parents.iter().enumerate() {
            let kind = if index == 0 { "from" } else { "merge" };
            self.stream.push_str(&format!("{kind} :{parent}\n"));
        }
        for (path, text) in files {
            self.stream.push_str(&format!(
                "M 100644 inline {path}\ndata {}\n{text}\n",
                text.len()
            ));
        }
        self.stream.push('\n');
        mark
    }
}

fn lane_history(lanes: usize) -> History {
    let mut history = History::default();
    let shared = |index: usize| format!("src/{}.txt", index % 20);
    let base: Vec<_> = (0..20)
        .map(|index| (shared(index), format!("line {index}\n")))
        .collect();
    let mut main = vec![history.commit("main", &[], &base)];
    for index in 0..lanes {
        let branch = format!("tg/l{index}");
        // Lanes fork from the first 40 states of main: most are far behind it,
        // and their checkouts stay small.
        let fork = main[(index * 7) % main.len().min(40)];
        let tip = *main.last().unwrap();
        let one = (format!("lane/{index}.txt"), format!("one {index}\n"));
        let two = (format!("lane/{index}b.txt"), format!("two {index}\n"));
        match index % CLASSES.len() {
            0 => {
                let lane = history.commit(&branch, &[fork], std::slice::from_ref(&one));
                main.push(history.commit("main", &[tip, lane], &[one]));
            }
            1 => {
                history.commit(&branch, &[fork], std::slice::from_ref(&one));
                main.push(history.commit("main", &[tip], &[one]));
            }
            2 => {
                let lane = history.commit(&branch, &[fork], std::slice::from_ref(&one));
                history.commit(&branch, &[lane], std::slice::from_ref(&two));
                main.push(history.commit("main", &[tip], &[one, two]));
            }
            3 => {
                history.commit(&branch, &[fork], &[(shared(index), format!("{index}\n"))]);
            }
            _ => {
                history.commit(&branch, &[fork], &[one]);
            }
        }
    }
    history
}

#[test]
fn json_streams_one_line_per_worktree_then_a_summary() {
    let fixture = Fixture::new(30);
    let mut rows = fixture.rows(&["--merged", "--cherry"]);
    let summary = rows.pop().unwrap();
    assert_eq!(summary["type"], "summary");
    assert_eq!(summary["applied"], false);
    assert_eq!(summary["kept"], 18, "{summary}");
    assert_eq!(rows.len(), 30);
    for index in 0..30 {
        let path = fixture.lane(index);
        let matching: Vec<&Value> = rows
            .iter()
            .filter(|row| row["path"] == path.to_str().unwrap())
            .collect();
        assert_eq!(matching.len(), 1, "one line for {}", path.display());
        let row = matching[0];
        // Without --contained a squash merge is only known to be unique.
        let class = CLASSES[index % CLASSES.len()].replace("contained", "unique");
        let action = if class == "unique" { "keep" } else { "remove" };
        assert_eq!(row["type"], "worktree");
        assert_eq!(row["class"], class, "{row}");
        assert_eq!(row["action"], action, "{row}");
    }

    // With --contained every tree already in main is reported against it.
    let mut rows = fixture.rows(&["--merged", "--cherry", "--contained"]);
    assert_eq!(rows.pop().unwrap()["kept"], 12);
    let contained = rows.iter().filter(|row| row["class"] == "contained");
    assert_eq!(contained.count(), 18);
    assert!(
        rows.iter()
            .filter(|row| row["action"] == "remove")
            .all(|row| row["reason"] == "contained by main")
    );
}

#[test]
fn apply_streams_the_outcome_of_each_removal() {
    let fixture = Fixture::new(5);
    let mut rows = fixture.rows(&["--merged", "--apply"]);
    let summary = rows.pop().unwrap();
    assert_eq!(summary["removed"], 1, "{summary}");
    assert_eq!(summary["kept"], 4, "{summary}");
    assert_eq!(rows.len(), 5);
    let removed: Vec<&Value> = rows
        .iter()
        .filter(|row| row["action"] == "removed")
        .collect();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0]["path"], fixture.lane(0).to_str().unwrap());
    assert!(removed[0]["size_bytes"].is_u64());
    assert!(!fixture.lane(0).exists() && fixture.lane(1).exists());
}

/// One worktree blocks Git forever, so the run cannot finish on its own: every
/// other result must already be on stdout when the process is terminated.
#[test]
fn terminated_run_leaves_valid_partial_ndjson() {
    let fixture = Fixture::new(20);
    let fifo = fixture.lane(0).join(".gitignore");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut child = fixture
        .prune(&["--merged"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut output: Vec<String> = lines.by_ref().take(19).map(Result::unwrap).collect();
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    output.extend(lines.map(Result::unwrap));
    assert!(!child.wait().unwrap().success());
    // Both ends open never blocks; closing them releases the orphaned Git.
    drop(
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap(),
    );

    assert_eq!(output.len(), 19);
    for line in output {
        let row: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(row["type"], "worktree", "no summary: {row}");
        assert_ne!(row["path"], fixture.lane(0).to_str().unwrap());
    }
}

/// The issue's acceptance bench. Run it with
/// `cargo test -p thegn-host --test wt_prune_stream_process -- --ignored --nocapture`.
#[test]
#[ignore = "bench: builds 2,000 worktrees"]
fn two_thousand_worktrees_are_inspected_in_under_a_minute() {
    let fixture = Fixture::new(2000);
    let started = std::time::Instant::now();
    let rows = fixture.rows(&["--merged", "--cherry", "--contained", "--delete-branch"]);
    let elapsed = started.elapsed();
    thegn_core::outln!("inspected 2000 worktrees in {elapsed:?}");
    assert_eq!(rows.len(), 2001);
    assert_eq!(rows[2000]["kept"], 800);
    assert!(elapsed < std::time::Duration::from_secs(60), "{elapsed:?}");
}
