//! The CLI-facing half of the typed selected-runner route.
//!
//! `thegn-job-spec` owns the closed contract (`submit_selected`, the recipes,
//! the receipt) and the Sprites and Vercel executors own the remote work; this
//! module is the glue a command needs between them: capture the pinned source
//! identity of a worktree the way the executors verify it, build the typed spec
//! the route accepts, dispatch it to exactly one runner, and recognise a
//! recursive call from inside a selected job. It holds no credential and no
//! provider knowledge.

pub mod attempt;
pub mod ledger;
pub(crate) mod recovery;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
pub use thegn_cas::Digest;
use thegn_job_spec::{JobSpec, submit_selected};
pub use thegn_job_spec::{
    Recipe, RunnerDirectory, RunnerRefusal, SelectedCancel, SelectedCompletion, SelectedFailure,
    SelectedJobResult, SelectedRunner,
};

pub use crate::sprites::job::SELECTED_JOB_ENV;
use crate::sprites::job::{DirSnapshot, SnapshotContent, SnapshotSource};

/// True when this process runs inside a selected job: the executors' launch
/// scripts set [`SELECTED_JOB_ENV`] in the recipe's scrubbed environment, so a
/// `thegn job run` started by the recipe itself must refuse to recurse.
pub fn inside_selected_job() -> bool {
    marker_set(std::env::var_os(SELECTED_JOB_ENV).as_deref())
}

fn marker_set(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty() && value.to_str() != Some("0"))
}

/// The stable spelling of a recipe (its job-spec name).
pub fn recipe_name(recipe: Recipe) -> &'static str {
    match recipe {
        Recipe::CargoBuild => "cargo-build",
        Recipe::CargoTest => "cargo-test",
        Recipe::CargoClippy => "cargo-clippy",
        Recipe::CargoNextest => "cargo-nextest",
    }
}

/// The REAPI root digest of `root` as the executors capture it: the same
/// `.gitignore`-aware walk (`DirSnapshot`) they run before materializing, so a
/// tree edited between this call and the dispatch fails the executor's digest
/// check instead of running unpinned content.
pub fn capture_digest(root: &Path) -> Result<Digest> {
    DirSnapshot::new(root)
        .capture()
        .with_context(|| format!("cannot snapshot {}", root.display()))?
        .digest()
        .with_context(|| format!("cannot compute the source digest of {}", root.display()))
}

/// A source pinned to one claimed commit. It reads Git objects, never the
/// checked-out branch, index, or working tree.
#[derive(Debug, Clone)]
pub struct ExactCommitSource {
    root: PathBuf,
    commit: String,
}

impl ExactCommitSource {
    pub fn new(root: impl Into<PathBuf>, commit: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            commit: commit.into(),
        }
    }

    pub fn commit(&self) -> &str {
        &self.commit
    }
}

impl SnapshotSource for ExactCommitSource {
    fn capture(&self) -> Result<SnapshotContent> {
        let manifest = thegn_core::builder_tree::collect_commit(&self.root, &self.commit)
            .with_context(|| format!("cannot capture claimed commit {}", self.commit))?;
        let mut content = SnapshotContent::new();
        for entry in manifest.entries {
            if let Some(bytes) = entry.contents {
                content.insert_exact_commit_file(&entry.path, bytes, entry.mode == 0o100755)?;
            }
        }
        Ok(content)
    }
}

/// Capture the exact committed tree and submit its digest through the selected
/// runner admission path. The runner must be configured with the same exact
/// source; both its commit identity and recaptured bytes are checked before
/// execution.
pub fn run_selected_commit(
    runner: &dyn SelectedRunner,
    alias: &str,
    recipe: Recipe,
    exact_source: &ExactCommitSource,
    deadline: Duration,
    cancel: &SelectedCancel,
    admission: Duration,
) -> Result<Result<SelectedJobResult, SelectedFailure>> {
    if runner.exact_commit_identity() != Some(exact_source.commit()) {
        anyhow::bail!("selected runner is not bound to the claimed commit");
    }
    let content = exact_source.capture()?;
    let source = content
        .digest()
        .context("cannot compute the claimed commit source digest")?;
    let spec = pinned_spec(alias, recipe, &source, deadline)?;
    let directory = SingleRunner::new(alias, runner);
    Ok(submit_admitted(
        &spec,
        &source,
        &directory,
        cancel,
        admission,
        ADMISSION_POLL,
    ))
}

/// The typed spec the selected route accepts: a recipe, an explicit runner alias,
/// a pinned source and a deadline (the spec `timeout`). Nothing else is set, so
/// the route has no field it could silently ignore.
pub fn pinned_spec(
    alias: &str,
    recipe: Recipe,
    source: &Digest,
    deadline: Duration,
) -> Result<JobSpec> {
    let name = recipe_name(recipe);
    let value = serde_json::json!({
        "apiVersion": "thegn.dev/jobs/v0",
        "kind": "Job",
        "metadata": { "name": format!("selected-{name}") },
        "runner": alias,
        "recipe": name,
        "source": { "snapshot": source },
        "environment": { "image": "selected-runner" },
        "timeout": format!("{}s", deadline.as_secs().max(1)),
    });
    let spec: JobSpec =
        serde_json::from_value(value).context("cannot build the selected job spec")?;
    spec.validate()
        .context("the selected job spec is not valid")?;
    Ok(spec)
}

/// A directory that resolves exactly one alias to one runner. There is no
/// placement-based fallback: any other alias is unavailable.
pub struct SingleRunner<'a> {
    alias: &'a str,
    runner: &'a dyn SelectedRunner,
}

impl<'a> SingleRunner<'a> {
    pub fn new(alias: &'a str, runner: &'a dyn SelectedRunner) -> Self {
        Self { alias, runner }
    }
}

impl RunnerDirectory for SingleRunner<'_> {
    fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
        (alias == self.alias).then_some(self.runner)
    }
}

/// Snapshot `root`, pin its digest, and submit `recipe` to `runner` through the
/// typed route. The outer error is a local failure before anything was sent
/// (snapshot or spec); the inner result is the route's verdict.
///
/// `admission` bounds how long an unavailable runner is waited for (see
/// [`submit_admitted`]); `Duration::ZERO` fails at the first refusal.
///
/// Blocking: it walks the tree and the runner's `submit` blocks on its own
/// runtime, so call it from a plain thread, never from a runtime worker.
pub fn run_selected(
    runner: &dyn SelectedRunner,
    alias: &str,
    recipe: Recipe,
    root: &Path,
    deadline: Duration,
    cancel: &SelectedCancel,
    admission: Duration,
) -> Result<Result<SelectedJobResult, SelectedFailure>> {
    let source = capture_digest(root)?;
    let spec = pinned_spec(alias, recipe, &source, deadline)?;
    let directory = SingleRunner::new(alias, runner);
    Ok(submit_admitted(
        &spec,
        &source,
        &directory,
        cancel,
        admission,
        ADMISSION_POLL,
    ))
}

/// How often an unavailable runner is asked again during the admission wait.
const ADMISSION_POLL: Duration = Duration::from_millis(500);

/// `submit_selected`, but a runner that is transiently unavailable (the
/// directory cannot resolve it) is retried every `poll` for at most
/// `admission` before the refusal is returned. Only that refusal, raised
/// before anything was sent, is retried; every other verdict returns at once,
/// so a job that may have run is never submitted twice. A cancel ends the wait.
pub fn submit_admitted(
    spec: &JobSpec,
    source: &Digest,
    directory: &dyn RunnerDirectory,
    cancel: &SelectedCancel,
    admission: Duration,
    poll: Duration,
) -> Result<SelectedJobResult, SelectedFailure> {
    let started = std::time::Instant::now();
    loop {
        let verdict = submit_selected(spec, source, directory, cancel);
        let unavailable = matches!(
            verdict,
            Err(SelectedFailure::Refused(RunnerRefusal::RunnerUnavailable(
                _
            )))
        );
        if !unavailable || cancel.is_cancelled() {
            return verdict;
        }
        let waited = started.elapsed();
        if waited >= admission {
            return verdict;
        }
        // Blocking by design: the callers run on a plain worker thread.
        std::thread::sleep(poll.min(admission - waited));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Recording {
        alias: String,
        seen: Mutex<Vec<(Recipe, Digest, Duration)>>,
        completion: SelectedCompletion,
        exact_commit: Option<String>,
    }

    impl SelectedRunner for Recording {
        fn exact_commit_identity(&self) -> Option<&str> {
            self.exact_commit.as_deref()
        }

        fn submit(
            &self,
            runner_alias: &str,
            recipe: Recipe,
            source: &Digest,
            deadline: Duration,
            _cancel: &SelectedCancel,
        ) -> Result<SelectedJobResult, RunnerRefusal> {
            self.seen
                .lock()
                .unwrap()
                .push((recipe, source.clone(), deadline));
            Ok(SelectedJobResult {
                attempt_id: None,
                runner: runner_alias.to_owned(),
                recipe,
                source: source.clone(),
                completion: self.completion,
                log_tail: "ok".into(),
                truncated: false,
            })
        }
    }

    fn recording(alias: &str, completion: SelectedCompletion) -> Recording {
        Recording {
            alias: alias.to_owned(),
            seen: Mutex::new(Vec::new()),
            completion,
            exact_commit: None,
        }
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        dir
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let policy = thegn_core::git_run::GitPolicy::read(Duration::from_secs(10));
        match thegn_core::git_run::git_run(root, args, &policy, &cancel) {
            thegn_core::git_run::GitOutcome::Ok(bytes) => String::from_utf8(bytes).unwrap(),
            thegn_core::git_run::GitOutcome::EmptyOk => String::new(),
            other => panic!("git command failed: {other}"),
        }
    }

    fn committed_tree() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "core.hooksPath", "/dev/null"]);
        git(dir.path(), &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "committed bytes\n").unwrap();
        git(dir.path(), &["add", "src/main.rs"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "claimed",
            ],
        );
        let commit = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        (dir, commit)
    }

    #[test]
    fn the_recursion_marker_is_any_value_but_empty_or_zero() {
        assert!(!marker_set(None));
        assert!(!marker_set(Some(OsStr::new(""))));
        assert!(!marker_set(Some(OsStr::new("0"))));
        assert!(marker_set(Some(OsStr::new("1"))));
        assert!(marker_set(Some(OsStr::new("yes"))));
    }

    #[test]
    fn the_marker_name_is_the_one_the_launchers_set() {
        assert_eq!(SELECTED_JOB_ENV, "THEGN_SELECTED_JOB");
    }

    #[test]
    fn a_pinned_spec_is_valid_for_every_recipe_and_carries_the_deadline() {
        let digest = Digest::of(b"tree");
        for recipe in [
            Recipe::CargoBuild,
            Recipe::CargoTest,
            Recipe::CargoClippy,
            Recipe::CargoNextest,
        ] {
            let spec = pinned_spec("sprites-ci", recipe, &digest, Duration::from_secs(90)).unwrap();
            assert_eq!(spec.runner.as_deref(), Some("sprites-ci"));
            assert_eq!(spec.recipe, Some(recipe));
            assert_eq!(spec.timeout, "90s");
            assert!(spec.steps.is_empty());
        }
    }

    #[test]
    fn a_pinned_spec_refuses_an_invalid_runner_alias() {
        let digest = Digest::of(b"tree");
        let error = pinned_spec(
            "Not An Alias",
            Recipe::CargoBuild,
            &digest,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("runner"), "{error:#}");
    }

    #[test]
    fn the_directory_resolves_only_its_own_alias() {
        let runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        let directory = SingleRunner::new("sprites-ci", &runner);
        assert!(directory.resolve("sprites-ci").is_some());
        assert!(directory.resolve("vercel-other").is_none());
    }

    #[test]
    fn the_captured_digest_follows_the_tree_content() {
        let dir = tree();
        let first = capture_digest(dir.path()).unwrap();
        assert_eq!(first, capture_digest(dir.path()).unwrap());
        std::fs::write(dir.path().join("src/main.rs"), "fn main() { dirty(); }\n").unwrap();
        assert_ne!(first, capture_digest(dir.path()).unwrap());
    }

    #[test]
    fn exact_commit_source_ignores_a_moved_branch_and_dirty_worktree() {
        let (dir, commit) = committed_tree();
        std::fs::write(dir.path().join("src/main.rs"), "moved and dirty\n").unwrap();
        git(dir.path(), &["add", "src/main.rs"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "moved",
            ],
        );
        std::fs::write(dir.path().join("src/main.rs"), "uncommitted bytes\n").unwrap();

        let content = ExactCommitSource::new(dir.path(), &commit)
            .capture()
            .unwrap();
        assert_eq!(content.get("src/main.rs"), Some(&b"committed bytes\n"[..]));
        assert_eq!(content.len(), 1);

        let expected = content.digest().unwrap();
        let mut runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        runner.exact_commit = Some(commit.clone());
        let result = run_selected_commit(
            &runner,
            &runner.alias,
            Recipe::CargoBuild,
            &ExactCommitSource::new(dir.path(), &commit),
            Duration::from_secs(5),
            &SelectedCancel::new(),
            Duration::ZERO,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.source, expected);
        assert_eq!(runner.seen.lock().unwrap()[0].1, expected);
    }

    #[test]
    fn an_unknown_exact_commit_is_refused_before_runner_admission() {
        let (dir, _) = committed_tree();
        let runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        let error = run_selected_commit(
            &runner,
            &runner.alias,
            Recipe::CargoBuild,
            &ExactCommitSource::new(dir.path(), "0".repeat(40)),
            Duration::from_secs(5),
            &SelectedCancel::new(),
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("claimed commit"));
        assert!(runner.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn exact_source_materializes_project_files_and_refuses_protected_credentials() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "core.hooksPath", "/dev/null"]);
        git(dir.path(), &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(dir.path().join(".claude/settings.json"), "project config\n").unwrap();
        std::fs::write(dir.path().join(".envrc"), "use flake\n").unwrap();
        git(dir.path(), &["add", ".claude/settings.json", ".envrc"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "project files",
            ],
        );
        let commit = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        let content = ExactCommitSource::new(dir.path(), &commit)
            .capture()
            .unwrap();
        assert_eq!(
            content.get(".claude/settings.json"),
            Some(&b"project config\n"[..])
        );
        assert_eq!(content.get(".envrc"), Some(&b"use flake\n"[..]));

        std::fs::create_dir(dir.path().join(".ssh")).unwrap();
        std::fs::write(dir.path().join(".ssh/id_ed25519"), "credential\n").unwrap();
        git(dir.path(), &["add", ".ssh/id_ed25519"]);
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "credential",
            ],
        );
        let credential_commit = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        assert!(
            ExactCommitSource::new(dir.path(), credential_commit)
                .capture()
                .is_err()
        );
    }

    #[test]
    fn a_known_wrong_head_with_the_same_tree_is_refused_before_execution() {
        let (dir, claimed) = committed_tree();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "same tree, different commit",
            ],
        );
        let wrong_head = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
        assert_ne!(claimed, wrong_head);
        let mut runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        runner.exact_commit = Some(wrong_head);
        let error = run_selected_commit(
            &runner,
            &runner.alias,
            Recipe::CargoBuild,
            &ExactCommitSource::new(dir.path(), &claimed),
            Duration::from_secs(5),
            &SelectedCancel::new(),
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("not bound to the claimed commit"));
        assert!(runner.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn run_selected_pins_the_tree_and_forwards_recipe_and_deadline() {
        let dir = tree();
        let runner = recording("sprites-ci", SelectedCompletion::Exited(3));
        let cancel = SelectedCancel::new();
        let result = run_selected(
            &runner,
            &runner.alias,
            Recipe::CargoTest,
            dir.path(),
            Duration::from_secs(120),
            &cancel,
            Duration::ZERO,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.completion, SelectedCompletion::Exited(3));
        let seen = runner.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, Recipe::CargoTest);
        assert_eq!(seen[0].1, capture_digest(dir.path()).unwrap());
        assert_eq!(seen[0].2, Duration::from_secs(120));
    }

    #[test]
    fn run_selected_reports_a_local_snapshot_failure_before_any_dispatch() {
        let runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        let error = run_selected(
            &runner,
            &runner.alias,
            Recipe::CargoBuild,
            Path::new("/nonexistent/thegn-selected-job-root"),
            Duration::from_secs(5),
            &SelectedCancel::new(),
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("cannot snapshot"),
            "{error:#}"
        );
        assert!(runner.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_cancel_before_dispatch_never_reaches_the_runner() {
        let dir = tree();
        let runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        let cancel = SelectedCancel::new();
        cancel.cancel();
        let result = run_selected(
            &runner,
            &runner.alias,
            Recipe::CargoBuild,
            dir.path(),
            Duration::from_secs(5),
            &cancel,
            Duration::ZERO,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.completion, SelectedCompletion::Cancelled);
        assert!(runner.seen.lock().unwrap().is_empty());
    }

    /// A directory whose runner is unavailable for the first `down` lookups.
    struct Flaky<'a> {
        inner: &'a Recording,
        down: std::sync::atomic::AtomicUsize,
        lookups: std::sync::atomic::AtomicUsize,
    }

    impl RunnerDirectory for Flaky<'_> {
        fn resolve(&self, alias: &str) -> Option<&dyn SelectedRunner> {
            use std::sync::atomic::Ordering::SeqCst;
            self.lookups.fetch_add(1, SeqCst);
            let left = self.down.load(SeqCst);
            if left > 0 {
                self.down.store(left - 1, SeqCst);
                return None;
            }
            (alias == self.inner.alias).then_some(self.inner as &dyn SelectedRunner)
        }
    }

    fn flaky(runner: &Recording, down: usize) -> Flaky<'_> {
        Flaky {
            inner: runner,
            down: std::sync::atomic::AtomicUsize::new(down),
            lookups: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn admitted_spec(alias: &str) -> (JobSpec, Digest) {
        let source = Digest::of(b"tree");
        let spec = pinned_spec(alias, Recipe::CargoBuild, &source, Duration::from_secs(5)).unwrap();
        (spec, source)
    }

    #[test]
    fn a_runner_that_comes_up_within_the_bound_is_admitted() {
        let runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        let directory = flaky(&runner, 2);
        let (spec, source) = admitted_spec("sprites-ci");
        let result = submit_admitted(
            &spec,
            &source,
            &directory,
            &SelectedCancel::new(),
            Duration::from_secs(5),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(result.completion, SelectedCompletion::Exited(0));
        assert_eq!(runner.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_runner_that_stays_down_fails_closed_after_the_bound() {
        let runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        let directory = flaky(&runner, usize::MAX);
        let (spec, source) = admitted_spec("sprites-ci");
        let started = std::time::Instant::now();
        let failure = submit_admitted(
            &spec,
            &source,
            &directory,
            &SelectedCancel::new(),
            Duration::from_millis(40),
            Duration::from_millis(5),
        )
        .unwrap_err();
        assert!(matches!(
            failure,
            SelectedFailure::Refused(RunnerRefusal::RunnerUnavailable(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(runner.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_zero_bound_does_not_wait() {
        let runner = recording("sprites-ci", SelectedCompletion::Exited(0));
        let directory = flaky(&runner, usize::MAX);
        let (spec, source) = admitted_spec("sprites-ci");
        let failure = submit_admitted(
            &spec,
            &source,
            &directory,
            &SelectedCancel::new(),
            Duration::ZERO,
            Duration::from_secs(60),
        )
        .unwrap_err();
        assert!(matches!(failure, SelectedFailure::Refused(_)));
        assert_eq!(
            directory.lookups.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }
}
