//! Hermetic git fixture for the perf benches.
//!
//! Builds a throwaway repo with `n` linked worktrees (a configurable subset
//! dirtied) and a bare `origin` so `ahead_behind` resolves an upstream — the
//! same shape `test/perf/lib/fixture.sh` builds for the process-level harness.
//! Keep the two in sync.
//!
//! IMPORTANT: returns `GitLoc::Local` values constructed directly — never via
//! `GitLoc::for_worktree`, which opens the daily thegn DB. `HOME`,
//! `GIT_CONFIG_GLOBAL` and `XDG_STATE_HOME` are pointed at the tempdir so the
//! bench can't read the developer's gitconfig or touch real state (and because
//! `~/.gitconfig` is masked as a *directory* in some sandboxes).

use std::path::Path;
use tempfile::TempDir;
use thegn_core::remote::GitLoc;

/// A built fixture. Hold it for the lifetime of the bench — dropping it removes
/// the tempdir.
pub struct GitFixture {
    /// Owns the tempdir; never read directly — held so its `Drop` cleans up when
    /// the fixture goes out of scope.
    #[allow(dead_code)]
    pub dir: TempDir,
    pub worktrees: Vec<GitLoc>,
}

fn git(dir: &Path, args: &[&str], home: &Path, gitconfig: &Path) {
    // `git -C dir` with GIT_DIR/GIT_WORK_TREE/etc. scrubbed so the fixture can't
    // write to an outer repo's shared config (the core.worktree pollution bug).
    let status = thegn_core::util::git_cmd(dir)
        .args(args)
        .env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", gitconfig)
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {:?} failed", args);
}

/// Build a fixture with `n` worktrees, `dirty` of them carrying an uncommitted
/// file. Returns the fixture (hold it alive) — use `.worktrees` for the locs.
pub fn build(n: usize, dirty: usize) -> GitFixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    let gitconfig = root.join("gitconfig");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        &gitconfig,
        "[user]\n\tname = bench\n\temail = bench@example.invalid\n[init]\n\tdefaultBranch = main\n",
    )
    .unwrap();
    // Belt-and-suspenders: keep any DB access (shouldn't happen) off real state.
    unsafe {
        std::env::set_var("XDG_STATE_HOME", root.join("state"));
    }

    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"], &home, &gitconfig);
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..20 {
        std::fs::write(repo.join(format!("file_{i}.txt")), format!("line {i}\n")).unwrap();
        std::fs::write(src.join(format!("mod_{i}.rs")), format!("fn f{i}() {{}}\n")).unwrap();
    }
    git(&repo, &["add", "-A"], &home, &gitconfig);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"],
        &home,
        &gitconfig,
    );

    // Bare origin so ahead/behind has an upstream.
    let origin = root.join("origin.git");
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            repo.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
        &home,
        &gitconfig,
    );
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
        &home,
        &gitconfig,
    );
    git(&repo, &["fetch", "-q", "origin"], &home, &gitconfig);

    let wt_root = root.join("worktrees");
    std::fs::create_dir_all(&wt_root).unwrap();
    let mut worktrees = Vec::with_capacity(n);
    for i in 0..n {
        let wt = wt_root.join(format!("wt-{i}"));
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("wt-{i}"),
                wt.to_str().unwrap(),
                "main",
            ],
            &home,
            &gitconfig,
        );
        // Track origin/main so ahead/behind does real work.
        git(
            &wt,
            &[
                "branch",
                "-q",
                "--set-upstream-to=origin/main",
                &format!("wt-{i}"),
            ],
            &home,
            &gitconfig,
        );
        if i < dirty {
            std::fs::write(wt.join("UNCOMMITTED.txt"), "scratch\n").unwrap();
        }
        // Constructed directly — never GitLoc::for_worktree (opens the DB).
        worktrees.push(GitLoc::Local(wt));
    }

    GitFixture { dir, worktrees }
}

/// Build one linked worktree with `files` committed text files, half of which
/// are rewritten with added and removed lines to produce a worktree-vs-HEAD diff.
/// The fixture owns the tempdir; use `.worktrees` for its single local GitLoc.
pub fn build_diff(files: usize) -> GitFixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    let gitconfig = root.join("gitconfig");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        &gitconfig,
        "[user]\n\tname = bench\n\temail = bench@example.invalid\n[init]\n\tdefaultBranch = main\n",
    )
    .unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"], &home, &gitconfig);
    for index in 0..files {
        let subdir = repo.join(format!("src/{}", index / 100));
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(
            subdir.join(format!("f_{index}.txt")),
            format!("file {index}\nold line {index}\nend {index}\n"),
        )
        .unwrap();
    }
    git(&repo, &["add", "-A"], &home, &gitconfig);
    git(
        &repo,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"],
        &home,
        &gitconfig,
    );

    let wt = root.join("worktrees/diff");
    if let Some(parent) = wt.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "bench-diff",
            wt.to_str().unwrap(),
            "main",
        ],
        &home,
        &gitconfig,
    );
    for index in (0..files).step_by(2) {
        let subdir = wt.join(format!("src/{}", index / 100));
        std::fs::write(
            subdir.join(format!("f_{index}.txt")),
            format!("file {index}\nnew line {index}\nextra line {index}\n"),
        )
        .unwrap();
    }

    GitFixture {
        dir,
        worktrees: vec![GitLoc::Local(wt)],
    }
}

/// Clone the source repository at its current HEAD into a disposable worktree
/// and append a deterministic line to the first `edits` tracked Rust/Markdown
/// files. Source working-tree changes are never copied or modified.
pub fn build_diff_from_repo(source: &Path, edits: usize) -> GitFixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let home = root.join("home");
    let gitconfig = root.join("gitconfig");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        &gitconfig,
        "[user]\n\tname = bench\n\temail = bench@example.invalid\n[init]\n\tdefaultBranch = main\n",
    )
    .unwrap();

    let repo = root.join("thegn");
    git(
        root,
        &[
            "clone",
            "-q",
            "--shared",
            "--no-checkout",
            source.to_str().expect("UTF-8 source path"),
            repo.to_str().expect("UTF-8 fixture path"),
        ],
        &home,
        &gitconfig,
    );
    git(
        &repo,
        &["checkout", "-q", "--detach", "HEAD"],
        &home,
        &gitconfig,
    );
    let output = thegn_core::util::git_cmd(&repo)
        .args(["ls-files", "-z"])
        .env("HOME", &home)
        .env("GIT_CONFIG_GLOBAL", &gitconfig)
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("spawn git ls-files");
    assert!(output.status.success(), "git ls-files failed");
    let candidates = output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|path| std::str::from_utf8(path).ok())
        .filter(|path| path.ends_with(".rs") || path.ends_with(".md"))
        .filter(|path| {
            std::fs::symlink_metadata(repo.join(path))
                .is_ok_and(|metadata| metadata.file_type().is_file())
        })
        .filter(|path| std::fs::read_to_string(repo.join(path)).is_ok())
        .take(edits)
        .collect::<Vec<_>>();
    assert_eq!(
        candidates.len(),
        edits,
        "not enough tracked text files to edit"
    );
    for path in candidates {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(repo.join(path))
            .expect("open benchmark edit");
        file.write_all(b"\n// THE-673 benchmark edit\n")
            .expect("write benchmark edit");
    }
    GitFixture {
        dir,
        worktrees: vec![GitLoc::Local(repo)],
    }
}
