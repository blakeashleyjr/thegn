//! THE-97 (B): refuse a pipeline stage launch whose composed sandbox could not do the stage's job.

use std::path::{Path, PathBuf};

use thegn_core::sandbox::{Backend, Mount};
use thegn_core::sandbox_worker_ready::{
    CallbackBinary, WorkerFacts, WorkerReadiness, classify_worker, launch_hold_reason,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StageWorkerHold(pub String);

impl std::fmt::Display for StageWorkerHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StageWorkerHold {}

pub(crate) struct StageHoldFacts<'a> {
    pub backend: Backend,
    pub local: bool,
    pub worktree: &'a Path,
    pub mounts: &'a [Mount],
    pub git_common_dir: Option<&'a Path>,
    pub provider_homes: &'a [PathBuf],
    pub callback_ok: bool,
}

pub(crate) fn stage_git_common_dir(worktree: &Path) -> Option<PathBuf> {
    let common = thegn_core::util::git_common_dir(worktree);
    let common = std::fs::canonicalize(&common).unwrap_or(common);
    // Compare like with like: `common` is canonical, so a worktree reached
    // through a symlink (`/tmp` on macOS, a symlinked `$HOME`) must be
    // canonicalized too, or a main checkout's own `.git` looks external.
    let canonical_worktree = std::fs::canonicalize(worktree).ok();
    let inside =
        common.starts_with(worktree) || canonical_worktree.is_some_and(|wt| common.starts_with(wt));
    (!inside).then_some(common)
}

pub(crate) fn stage_worker_hold(
    stage: &str,
    facts: &StageHoldFacts<'_>,
) -> Option<StageWorkerHold> {
    if !facts.local {
        return None;
    }
    let callback = if facts.callback_ok {
        CallbackBinary::Present
    } else {
        CallbackBinary::Missing
    };
    let homes: Vec<Option<&Path>> = if facts.provider_homes.is_empty() {
        vec![None]
    } else {
        facts
            .provider_homes
            .iter()
            .map(|home| Some(home.as_path()))
            .collect()
    };
    for home in homes {
        let readiness = classify_worker(&WorkerFacts {
            linux_host: cfg!(target_os = "linux"),
            backend: facts.backend,
            mounts: facts.mounts,
            worktree: facts.worktree,
            git_common_dir: facts.git_common_dir,
            callback,
            provider_home: home,
            provider_home_exists: home.is_none_or(Path::is_dir),
        });
        if let Some(reason) = launch_hold_reason(readiness) {
            let at = if readiness == WorkerReadiness::ProviderHomeUnavailable {
                home.map(|path| format!(" (credential home {})", path.display()))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            return Some(StageWorkerHold(format!(
                "stage `{stage}` launch refused: stage-worker readiness `{}` for {} (backend `{}`): {reason}{at}; fix the sandbox mounts (see `thegn doctor`); no worker was started",
                readiness.as_str(),
                facts.worktree.display(),
                facts.backend.label()
            )));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use anyhow::Error;
    use thegn_core::sandbox::{Backend, Mount};

    use super::{StageHoldFacts, StageWorkerHold, stage_git_common_dir, stage_worker_hold};

    fn rw(dest: &str, ro: bool) -> Mount {
        Mount {
            host: dest.into(),
            dest: dest.into(),
            ro,
            cache: false,
        }
    }

    fn facts<'a>(
        mounts: &'a [Mount],
        common: Option<&'a Path>,
        homes: &'a [PathBuf],
    ) -> StageHoldFacts<'a> {
        StageHoldFacts {
            backend: Backend::Bwrap,
            local: true,
            worktree: Path::new("/work/tree"),
            mounts,
            git_common_dir: common,
            provider_homes: homes,
            callback_ok: true,
        }
    }

    fn linux_hold(stage: &str, facts: &StageHoldFacts<'_>) -> Option<StageWorkerHold> {
        if cfg!(target_os = "linux") {
            stage_worker_hold(stage, facts)
        } else {
            None
        }
    }

    #[test]
    fn stage_worker_hold_passes_a_writable_worktree_and_git_dir() {
        let mounts = [rw("/work/tree", false), rw("/git/common", false)];
        assert!(linux_hold("plan", &facts(&mounts, Some(Path::new("/git/common")), &[])).is_none());
    }

    #[test]
    fn stage_worker_hold_names_a_read_only_git_dir() {
        // The hold is a bwrap-mount judgement; other platforms never hold.
        if !cfg!(target_os = "linux") {
            return;
        }
        let mounts = [rw("/work/tree", false), rw("/git/common", true)];
        let hold =
            linux_hold("plan", &facts(&mounts, Some(Path::new("/git/common")), &[])).unwrap();
        for text in [
            "stage `plan` launch refused",
            "cannot-write-git-metadata",
            "bwrap",
            "no worker was started",
        ] {
            assert!(hold.0.contains(text));
        }
    }

    #[test]
    fn stage_worker_hold_names_a_read_only_worktree() {
        // The hold is a bwrap-mount judgement; other platforms never hold.
        if !cfg!(target_os = "linux") {
            return;
        }
        let mounts = [rw("/work/tree", true), rw("/git/common", false)];
        let hold =
            linux_hold("plan", &facts(&mounts, Some(Path::new("/git/common")), &[])).unwrap();
        assert!(hold.0.contains("cannot-write-worktree"));
    }

    #[test]
    fn stage_worker_hold_ignores_a_main_checkout_git_dir() {
        let mounts = [rw("/work/tree", false)];
        assert!(linux_hold("plan", &facts(&mounts, None, &[])).is_none());
    }

    #[test]
    fn stage_worker_hold_names_a_stale_callback() {
        // The hold is a bwrap-mount judgement; other platforms never hold.
        if !cfg!(target_os = "linux") {
            return;
        }
        let mounts = [rw("/work/tree", false)];
        let mut facts = facts(&mounts, None, &[]);
        facts.callback_ok = false;
        assert!(
            linux_hold("plan", &facts)
                .unwrap()
                .0
                .contains("callback-unavailable")
        );
    }

    #[test]
    fn stage_worker_hold_names_a_missing_provider_home() {
        // The hold is a bwrap-mount judgement; other platforms never hold.
        if !cfg!(target_os = "linux") {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("missing-home");
        let mounts = [rw("/work/tree", false), rw(home.to_str().unwrap(), false)];
        let homes = [home.clone()];
        let hold = linux_hold("plan", &facts(&mounts, None, &homes)).unwrap();
        assert!(hold.0.contains("provider-home-unavailable"));
        assert!(hold.0.contains(&home.display().to_string()));
    }

    #[test]
    fn stage_worker_hold_accepts_an_existing_writable_provider_home() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().to_path_buf();
        let mounts = [rw("/work/tree", false), rw(home.to_str().unwrap(), false)];
        let homes = [home];
        assert!(linux_hold("plan", &facts(&mounts, None, &homes)).is_none());
    }

    #[test]
    fn stage_worker_hold_never_holds_an_unsupported_backend() {
        let mounts = [];
        let mut facts = facts(&mounts, None, &[]);
        facts.backend = Backend::Systemd;
        assert!(stage_worker_hold("plan", &facts).is_none());
    }

    #[test]
    fn stage_worker_hold_skips_a_remote_placement() {
        let mounts = [rw("/work/tree", true)];
        let mut facts = facts(&mounts, None, &[]);
        facts.local = false;
        assert!(stage_worker_hold("plan", &facts).is_none());
    }

    #[test]
    fn stage_worker_hold_is_a_typed_error() {
        let error = Error::new(StageWorkerHold("x".into()));
        assert!(error.downcast_ref::<StageWorkerHold>().is_some());
        assert_eq!(error.to_string(), "x");
    }

    /// A main checkout reached through a symlinked path owns its `.git`; it
    /// must not be reported as an external common dir (which made the hold
    /// demand a separate writable mount for it and refuse the stage).
    #[cfg(unix)]
    #[test]
    fn stage_git_common_dir_ignores_a_main_checkout_behind_a_symlink() {
        let state = crate::testenv::IsolatedState::new();
        let repo = state.root().join("real-repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        let link = state.root().join("linked-repo");
        std::os::unix::fs::symlink(&repo, &link).unwrap();

        assert_eq!(stage_git_common_dir(&repo), None);
        assert_eq!(stage_git_common_dir(&link), None);
    }

    #[test]
    fn stage_git_common_dir_normalizes_a_linked_worktree() {
        let state = crate::testenv::IsolatedState::new();
        let repo = state.root().join("repo");
        let worktree = state.root().join("worktree");
        std::fs::create_dir(&repo).unwrap();

        fn git(dir: &Path, args: &[&str]) {
            let mut command = thegn_core::util::git_cmd(dir);
            command
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1");
            crate::bounded_git_probe::capture(
                command,
                None,
                "stage-worker-hold linked-worktree fixture",
            )
            .unwrap_or_else(|error| panic!("git {args:?} failed: {error}"));
        }

        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("seed"), "seed\n").unwrap();
        git(&repo, &["add", "seed"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=stage-worker-test",
                "-c",
                "user.email=stage-worker-test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "base",
            ],
        );
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "worker",
                worktree.to_str().unwrap(),
            ],
        );

        let common = stage_git_common_dir(&worktree).expect("linked worktree has a common dir");
        assert!(
            !common
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir)),
            "common dir retained a parent component: {}",
            common.display()
        );
        assert_eq!(common, std::fs::canonicalize(repo.join(".git")).unwrap());
    }
}
