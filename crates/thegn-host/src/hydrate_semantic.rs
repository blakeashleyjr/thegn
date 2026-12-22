//! Semantic (entity-level) summary of a worktree's pending changes, computed
//! on the hydration thread — extracted from `hydrate.rs` (at the god-file
//! hard cap). One `git diff HEAD` subprocess + a tree-sitter parse per
//! changed file, capped so a sprawling change never balloons hydration.

/// Compute the entity-level summary of a worktree's pending changes from
/// `git diff HEAD` (semantic git layer). Runs on the hydration thread: one diff
/// subprocess + a tree-sitter parse per changed file. Capped at 50 files so a
/// sprawling change never balloons hydration; `None` when there's nothing to
/// show or git/parse yields no entities.
pub(crate) fn compute_entity_summary(
    loc: &thegn_core::remote::GitLoc,
    diff_entries: &[thegn_svc::git::DiffEntry],
) -> Option<thegn_core::semantic::EntitySummary> {
    use thegn_core::semantic::{EntitySummary, Lang, entities_for_diff};
    if diff_entries.is_empty() || diff_entries.len() > 50 {
        return None;
    }
    // The entity parse reads each changed file's working-tree source from the
    // local filesystem. A remote or provider worktree's path names a directory
    // on the far side, so reading it here would parse an unrelated host file
    // (or nothing) against the remote diff's hunks and misattribute churn.
    let thegn_core::remote::GitLoc::Local(root) = loc else {
        return None;
    };
    // Same sanitized flags the git backend uses (see svc SANITIZED_DIFF) so the
    // patch parses cleanly: no color/ext-diff/textconv/renames, 3 lines of
    // context. The hunks are matched against the working-tree source, so a
    // textconv driver (which also runs a repo-configured command) must not
    // rewrite them. `parse_patch` only strips `a/`/`b/` and never unescapes a
    // quoted path, so mnemonic `c/`/`w/` prefixes and octal-escaped non-ASCII
    // names are turned off too.
    let diff = match loc.git_text(&[
        "-c",
        "diff.noprefix=false",
        "-c",
        "diff.mnemonicPrefix=false",
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "-U3",
        "HEAD",
    ]) {
        Ok(diff) => diff,
        Err(error) => {
            tracing::debug!(%error, "could not read semantic git diff");
            return None;
        }
    };
    let mut per_file = Vec::new();
    for f in thegn_core::patch::parse_patch(&diff) {
        let Some(lang) = Lang::from_path(&f.new_path) else {
            continue;
        };
        let Ok(src) = std::fs::read_to_string(root.join(&f.new_path)) else {
            continue;
        };
        let changes = entities_for_diff(&src, lang, &f.hunks);
        if !changes.is_empty() {
            per_file.push((f.new_path.clone(), changes));
        }
    }
    let summary = EntitySummary::new(per_file);
    (!summary.per_file.is_empty()).then_some(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end over the I/O seam: a real temp git repo with an edited
    /// entity-bearing file → `compute_entity_summary` parses the diff + source
    /// and attributes churn to the function.
    #[test]
    fn compute_entity_summary_over_a_real_repo() {
        use thegn_core::util::{git_cmd, git_out};
        let dir = std::env::temp_dir().join(format!("tg-sem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&dir).unwrap();
        // test code: fixture setup, never on the event loop.
        #[expect(clippy::disallowed_methods)]
        let run = |args: &[&str]| {
            assert!(
                git_cmd(&dir).args(args).status().unwrap().success(),
                "git {args:?}"
            );
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t.t"]);
        run(&["config", "user.name", "t"]);
        // Hermetic vs the developer's global gitconfig (a signing key isn't
        // reachable in sandboxed test runs).
        run(&["config", "commit.gpgsign", "false"]);
        let file = dir.join("lib.rs");
        std::fs::write(&file, "fn greet() -> u8 {\n    1\n}\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        // Edit the function body → a real `git diff HEAD`.
        std::fs::write(&file, "fn greet() -> u8 {\n    42\n}\n").unwrap();

        let loc = thegn_core::remote::GitLoc::for_worktree(&dir);
        // A non-empty diff_entries list (only its length gates the call).
        let entries = vec![thegn_svc::git::DiffEntry {
            path: "lib.rs".into(),
            added: 1,
            deleted: 1,
            binary: false,
        }];
        let summary = compute_entity_summary(&loc, &entries).expect("entity summary");
        assert_eq!(summary.per_file.len(), 1, "{summary:?}");
        let (path, changes) = &summary.per_file[0];
        assert_eq!(path, "lib.rs");
        assert_eq!(changes[0].name, "greet");
        assert!(changes[0].added > 0 && changes[0].deleted > 0);
        let impact = summary.impact.expect("impact");
        assert_eq!(impact.entities, 1);

        // A clean repo (no diff vs HEAD) yields None because an empty typed
        // Git response parses to no changed names.
        run(&["checkout", "--", "lib.rs"]);
        assert!(git_out(&dir, &["diff", "--name-only", "HEAD"]).is_none());
        assert!(compute_entity_summary(&loc, &entries).is_none());

        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    /// A provider worktree whose in-env path happens to exist on the host:
    /// the diff comes from the env's repo, but the source must never be read
    /// from the host's same-named directory (a different file entirely).
    #[test]
    fn compute_entity_summary_never_reads_a_remote_worktree_from_the_host() {
        use thegn_core::util::git_cmd;
        let env_repo = tempfile::tempdir().unwrap();
        let host_dir = tempfile::tempdir().unwrap();
        // test code: fixture setup, never on the event loop.
        #[expect(clippy::disallowed_methods)]
        let run = |args: &[&str]| {
            assert!(
                git_cmd(env_repo.path())
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?}"
            );
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t.t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        let file = env_repo.path().join("lib.rs");
        std::fs::write(&file, "fn inside_env() -> u8 {\n    1\n}\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        std::fs::write(&file, "fn inside_env() -> u8 {\n    42\n}\n").unwrap();
        // The host directory at the same path string holds unrelated source.
        std::fs::write(
            host_dir.path().join("lib.rs"),
            "fn host_copy() -> u8 {\n    7\n}\n",
        )
        .unwrap();

        // The "env" runs git against env_repo whatever `-C` path it is given.
        let env_git = env_repo.path().join(".git");
        let loc = thegn_core::remote::GitLoc::provider(
            vec![
                "env".into(),
                format!("GIT_DIR={}", env_git.display()),
                format!("GIT_WORK_TREE={}", env_repo.path().display()),
            ],
            host_dir.path().to_string_lossy().into_owned(),
        );
        let entries = vec![thegn_svc::git::DiffEntry {
            path: "lib.rs".into(),
            added: 1,
            deleted: 1,
            binary: false,
        }];
        assert!(
            compute_entity_summary(&loc, &entries).is_none(),
            "a remote worktree's entities must not be parsed from host files"
        );
    }

    /// A committed `file_name` holding `greet`, then edited in the working tree.
    /// `config` runs as repo-local `git config` pairs before the edit.
    #[expect(
        clippy::disallowed_methods,
        reason = "test code: fixture setup, never on the event loop"
    )]
    fn edited_repo(file_name: &str, config: &[(&str, &str)]) -> tempfile::TempDir {
        use thegn_core::util::git_cmd;
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            assert!(
                git_cmd(dir.path()).args(args).status().unwrap().success(),
                "git {args:?}"
            );
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t.t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        let file = dir.path().join(file_name);
        std::fs::write(&file, "fn greet() -> u8 {\n    1\n}\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        for (key, value) in config {
            run(&["config", key, value]);
        }
        std::fs::write(&file, "fn greet() -> u8 {\n    42\n}\n").unwrap();
        dir
    }

    fn one_entry(path: &str) -> Vec<thegn_svc::git::DiffEntry> {
        vec![thegn_svc::git::DiffEntry {
            path: path.into(),
            added: 1,
            deleted: 1,
            binary: false,
        }]
    }

    /// `diff.mnemonicPrefix=true` makes `git diff HEAD` print `c/`/`w/`
    /// prefixes, which `parse_patch` does not strip: the source lookup then
    /// read `w/lib.rs` and the summary silently vanished.
    #[test]
    fn compute_entity_summary_ignores_a_mnemonic_prefix_config() {
        let dir = edited_repo("lib.rs", &[("diff.mnemonicPrefix", "true")]);
        let loc = thegn_core::remote::GitLoc::for_worktree(dir.path());
        let summary = compute_entity_summary(&loc, &one_entry("lib.rs")).expect("entity summary");
        assert_eq!(summary.per_file.len(), 1, "{summary:?}");
        assert_eq!(summary.per_file[0].0, "lib.rs");
        assert_eq!(summary.per_file[0].1[0].name, "greet");
    }

    /// A non-ASCII file name is octal-escaped and quoted by the default
    /// `core.quotePath`, and `parse_patch` keeps the escapes, so the file was
    /// never found on disk and dropped from the summary.
    #[test]
    fn compute_entity_summary_reads_a_non_ascii_file_name() {
        let dir = edited_repo("café.rs", &[]);
        let loc = thegn_core::remote::GitLoc::for_worktree(dir.path());
        let summary = compute_entity_summary(&loc, &one_entry("café.rs")).expect("entity summary");
        assert_eq!(summary.per_file.len(), 1, "{summary:?}");
        assert_eq!(summary.per_file[0].0, "café.rs");
        assert_eq!(summary.per_file[0].1[0].name, "greet");
    }

    /// A repo-configured textconv driver must not run on the hydration
    /// thread: it executes an arbitrary command, and its output (not the
    /// working-tree source) would define the hunks matched against the file.
    #[cfg(unix)]
    #[test]
    fn compute_entity_summary_never_runs_a_textconv_driver() {
        let scratch = tempfile::tempdir().unwrap();
        let marker = scratch.path().join("textconv-ran");
        let textconv = format!("touch '{}'; cat", marker.display());
        let dir = edited_repo("lib.rs", &[("diff.mark.textconv", textconv.as_str())]);
        std::fs::write(dir.path().join(".gitattributes"), "lib.rs diff=mark\n").unwrap();
        let loc = thegn_core::remote::GitLoc::for_worktree(dir.path());
        let summary = compute_entity_summary(&loc, &one_entry("lib.rs")).expect("entity summary");
        assert_eq!(summary.per_file[0].1[0].name, "greet");
        assert!(!marker.exists(), "the textconv driver ran");
    }

    #[test]
    fn compute_entity_summary_returns_none_when_git_diff_fails() {
        let dir = tempfile::tempdir().unwrap();
        let loc = thegn_core::remote::GitLoc::Local(dir.path().to_path_buf());
        let entries = vec![thegn_svc::git::DiffEntry {
            path: "lib.rs".into(),
            added: 1,
            deleted: 1,
            binary: false,
        }];
        assert!(compute_entity_summary(&loc, &entries).is_none());
    }
}
