//! `thegn wt prune --merged`: which worktrees are safe to remove.
//!
//! Pure policy over facts the host gathered; no I/O. The host module of the
//! same name collects the facts and performs the removals.
//!
//! Refusals are checked in a fixed order, and the first one that applies is the
//! reported reason:
//!
//! 1. [`KeepReason::PrimaryCheckout`] — the repo's main checkout.
//! 2. [`KeepReason::TargetBranch`] — the worktree holds the merge target itself.
//! 3. [`KeepReason::ProviderSandbox`] — a provider sandbox must be landed or
//!    taken down explicitly.
//! 4. [`KeepReason::DetachedHead`] — no branch to prove merged.
//! 5. [`KeepReason::NotMerged`] — the branch is neither an ancestor nor an
//!    enabled patch-equivalent or empty branch (or Git could not say).
//! 6. [`KeepReason::NoWork`] — the branch tip equals the target tip and the
//!    cherry-aware mode is disabled.
//! 7. [`KeepReason::Dirty`] — uncommitted or untracked files.
//! 8. [`KeepReason::LiveProcess`] — a process has its cwd inside the worktree.
//! 9. [`KeepReason::LiveSession`] — held by a live session, active dispatch, or
//!    explicitly pinned lane.

/// Facts about one worktree, gathered by the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneFacts {
    pub path: String,
    /// Checked-out branch; `None` for a detached HEAD.
    pub branch: Option<String>,
    /// This is the repo's primary (main) checkout.
    pub is_primary: bool,
    /// The worktree's branch is the merge target.
    pub is_target_branch: bool,
    /// The branch is an ancestor of the target (unknown counts as `false`).
    pub ancestor_of_target: bool,
    /// Every unique commit has an equivalent patch in the target.
    pub patch_equivalent: bool,
    /// The branch has no commits beyond the target.
    pub empty: bool,
    /// Allow patch-equivalent and empty branches in addition to ancestors.
    pub cherry_enabled: bool,
    /// The branch tip is the very commit the target points at.
    pub tip_equals_target: bool,
    /// No user changes remain after ignoring untracked root `.thegn/` files.
    pub tree_clean: bool,
    /// First path reported as dirty, for explaining a refusal.
    pub dirty_path: Option<String>,
    /// Pids whose cwd lies inside the worktree.
    pub live_cwd_pids: Vec<u32>,
    /// Held by a running session or an active queue row.
    pub held_by_session: bool,
    /// Bound to a provider sandbox, which prune never destroys.
    pub provider_sandbox: bool,
}

/// Return the first status path that should keep a worktree from pruning.
/// Untracked files inside thegn's root metadata directory are disposable state;
/// every other porcelain entry, including tracked changes under `.thegn/`, is
/// still dirty.
///
/// The host reads `git status --porcelain=v1` through a trimming text helper,
/// so a first entry whose index column is a space (` M path`) can arrive as
/// `M path`; that shape is recognised so the reported path stays the path.
/// Git C-quotes paths with control or non-ASCII bytes (`?? ".thegn/caf\303\251"`),
/// and a quoted `.thegn/` entry is metadata like an unquoted one.
pub fn status_dirty_path(status: &str) -> Option<String> {
    status.lines().find_map(|line| {
        if line.is_empty() {
            return None;
        }
        // A trimmed ` X path` entry: one status letter, one space, then the
        // path. A real two-column code with a blank second column is always
        // followed by two spaces, so this shape cannot be an untrimmed entry.
        // Its code is never `??`, so the entry is dirty.
        if let Some((x, rest)) = line.split_at_checked(1)
            && x != " "
            && let Some(path) = rest.strip_prefix(' ')
            && !path.starts_with(' ')
        {
            return Some(path.to_string());
        }
        let Some((code, path)) = line.split_at_checked(2) else {
            return Some(line.to_string());
        };
        let Some(path) = path.strip_prefix(' ') else {
            return Some(line.to_string());
        };
        if code == "??" && (path.starts_with(".thegn/") || path.starts_with("\".thegn/")) {
            None
        } else {
            Some(path.to_string())
        }
    })
}

/// Why a worktree is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepReason {
    PrimaryCheckout,
    TargetBranch,
    DetachedHead,
    NotMerged,
    NoWork,
    Dirty,
    LiveProcess,
    LiveSession,
    ProviderSandbox,
}

impl KeepReason {
    /// Stable machine-readable token (JSON output).
    pub const fn code(self) -> &'static str {
        match self {
            Self::PrimaryCheckout => "primary-checkout",
            Self::TargetBranch => "target-branch",
            Self::DetachedHead => "detached-head",
            Self::NotMerged => "not-merged",
            Self::NoWork => "no-work",
            Self::Dirty => "dirty",
            Self::LiveProcess => "live-process",
            Self::LiveSession => "live-session",
            Self::ProviderSandbox => "provider-sandbox",
        }
    }

    /// Human sentence fragment.
    pub const fn describe(self) -> &'static str {
        match self {
            Self::PrimaryCheckout => "primary checkout",
            Self::TargetBranch => "holds the target branch",
            Self::DetachedHead => "detached HEAD",
            Self::NotMerged => "not merged into the target",
            Self::NoWork => "branch tip equals the target (no work on it yet)",
            Self::Dirty => "uncommitted or untracked changes",
            Self::LiveProcess => "a process is running inside it",
            Self::LiveSession => "held by a live session or pinned dispatch",
            Self::ProviderSandbox => {
                "bound to a provider sandbox: `thegn land --release-sandbox` or `thegn env down --worktree <wt>` first (prune never destroys a sandbox)"
            }
        }
    }
}

/// The verdict for one worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneDecision {
    /// Remove the worktree; `delete_branch` also deletes its eligible branch.
    /// [`decide`] never sets it: deleting branches is the caller's explicit
    /// opt-in (`--delete-branch`), so the policy verdict leaves branches alone.
    Remove {
        delete_branch: bool,
    },
    Keep(KeepReason),
}

/// Decide one worktree. See the module docs for the refusal order.
pub fn decide(f: &PruneFacts) -> PruneDecision {
    use KeepReason::*;
    if f.is_primary {
        return PruneDecision::Keep(PrimaryCheckout);
    }
    if f.is_target_branch {
        return PruneDecision::Keep(TargetBranch);
    }
    if f.provider_sandbox {
        return PruneDecision::Keep(ProviderSandbox);
    }
    if f.branch.as_deref().is_none_or(str::is_empty) {
        return PruneDecision::Keep(DetachedHead);
    }
    if !f.ancestor_of_target && !(f.cherry_enabled && (f.patch_equivalent || f.empty)) {
        return PruneDecision::Keep(NotMerged);
    }
    if f.tip_equals_target && !(f.cherry_enabled && f.empty) {
        return PruneDecision::Keep(NoWork);
    }
    if !f.tree_clean {
        return PruneDecision::Keep(Dirty);
    }
    if !f.live_cwd_pids.is_empty() {
        return PruneDecision::Keep(LiveProcess);
    }
    if f.held_by_session {
        return PruneDecision::Keep(LiveSession);
    }
    PruneDecision::Remove {
        delete_branch: false,
    }
}

/// Decide every worktree, preserving input order.
pub fn plan(facts: Vec<PruneFacts>) -> Vec<(String, PruneDecision)> {
    facts
        .into_iter()
        .map(|f| {
            let d = decide(&f);
            (f.path, d)
        })
        .collect()
}

/// One summary line for a decision, e.g. `remove /p (and branch)` or
/// `keep /p: not merged into the target`.
pub fn render(path: &str, decision: &PruneDecision) -> String {
    match decision {
        PruneDecision::Remove {
            delete_branch: true,
        } => format!("remove {path} (and branch)"),
        PruneDecision::Remove { .. } => format!("remove {path}"),
        PruneDecision::Keep(r) => format!("keep   {path}: {}", r.describe()),
    }
}

/// `(removable, kept)` counts of a plan.
pub fn counts(plan: &[(String, PruneDecision)]) -> (usize, usize) {
    let removable = plan
        .iter()
        .filter(|(_, d)| matches!(d, PruneDecision::Remove { .. }))
        .count();
    (removable, plan.len() - removable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removable() -> PruneFacts {
        PruneFacts {
            path: "/w/a".into(),
            branch: Some("tg/a".into()),
            is_primary: false,
            is_target_branch: false,
            ancestor_of_target: true,
            patch_equivalent: false,
            empty: false,
            cherry_enabled: false,
            tip_equals_target: false,
            tree_clean: true,
            dirty_path: None,
            live_cwd_pids: vec![],
            held_by_session: false,
            provider_sandbox: false,
        }
    }

    #[test]
    fn merged_clean_idle_is_removed_without_branch() {
        // Branch deletion is opt-in (`--delete-branch`); the policy verdict
        // must not claim it, or the dry run prints `(and branch)` for a
        // branch that is then kept.
        let d = decide(&removable());
        assert_eq!(
            d,
            PruneDecision::Remove {
                delete_branch: false
            }
        );
        assert_eq!(render("/w/a", &d), "remove /w/a");
    }

    #[test]
    fn status_dirty_path_names_trimmed_first_worktree_change() {
        // `git_text` trims the output, turning ` M src/lib.rs` into
        // `M src/lib.rs`; the reported path must not include the status code.
        assert_eq!(
            status_dirty_path("M src/lib.rs\n?? notes.txt").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(status_dirty_path("D gone.txt").as_deref(), Some("gone.txt"));
        // Untrimmed and staged shapes are unchanged.
        assert_eq!(
            status_dirty_path(" M src/lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            status_dirty_path("M  staged.rs").as_deref(),
            Some("staged.rs")
        );
        assert_eq!(status_dirty_path("MM both.rs").as_deref(), Some("both.rs"));
    }

    #[test]
    fn status_dirty_path_ignores_quoted_untracked_thegn_metadata() {
        // Git C-quotes non-ASCII and control bytes in porcelain v1 paths.
        let status = "?? \".thegn/caf\\303\\251.json\"\n?? \".thegn/a\\tb\"";
        assert_eq!(status_dirty_path(status), None);
        // A quoted user file outside `.thegn/` is still dirty.
        assert_eq!(
            status_dirty_path("?? \"caf\\303\\251.txt\"").as_deref(),
            Some("\"caf\\303\\251.txt\"")
        );
    }

    #[test]
    fn plan_removes_worktree_with_only_thegn_metadata_untracked() {
        let status = "?? .thegn/state.json\n?? .thegn/cache/item";
        let dirty_path = status_dirty_path(status);
        assert_eq!(dirty_path, None);
        let mut facts = removable();
        facts.tree_clean = dirty_path.is_none();
        facts.dirty_path = dirty_path;
        assert!(matches!(
            plan(vec![facts])[0].1,
            PruneDecision::Remove { .. }
        ));
    }

    #[test]
    fn plan_keeps_worktree_with_other_untracked_file_and_names_it() {
        let dirty_path = status_dirty_path("?? user-data.txt");
        assert_eq!(dirty_path.as_deref(), Some("user-data.txt"));
        assert_eq!(
            status_dirty_path(" M .thegn/state.json").as_deref(),
            Some(".thegn/state.json")
        );
        let mut facts = removable();
        facts.tree_clean = dirty_path.is_none();
        facts.dirty_path = dirty_path;
        assert_eq!(facts.dirty_path.as_deref(), Some("user-data.txt"));
        assert_eq!(
            plan(vec![facts])[0].1,
            PruneDecision::Keep(KeepReason::Dirty)
        );
    }

    /// Test-only closure that mutates a baseline fact set to trigger one reason.
    type FactMutator = Box<dyn Fn(&mut PruneFacts)>;

    #[test]
    fn each_reason_fires_alone() {
        let cases: Vec<(FactMutator, KeepReason)> = vec![
            (
                Box::new(|f| f.is_primary = true),
                KeepReason::PrimaryCheckout,
            ),
            (
                Box::new(|f| f.is_target_branch = true),
                KeepReason::TargetBranch,
            ),
            (Box::new(|f| f.branch = None), KeepReason::DetachedHead),
            (
                Box::new(|f| f.branch = Some(String::new())),
                KeepReason::DetachedHead,
            ),
            (
                Box::new(|f| f.ancestor_of_target = false),
                KeepReason::NotMerged,
            ),
            (Box::new(|f| f.tip_equals_target = true), KeepReason::NoWork),
            (Box::new(|f| f.tree_clean = false), KeepReason::Dirty),
            (
                Box::new(|f| f.live_cwd_pids = vec![7]),
                KeepReason::LiveProcess,
            ),
            (
                Box::new(|f| f.held_by_session = true),
                KeepReason::LiveSession,
            ),
            (
                Box::new(|f| f.provider_sandbox = true),
                KeepReason::ProviderSandbox,
            ),
        ];
        for (mutate, want) in cases {
            let mut f = removable();
            mutate(&mut f);
            assert_eq!(decide(&f), PruneDecision::Keep(want));
        }
    }

    #[test]
    fn refusal_order_is_fixed() {
        let mut f = removable();
        f.is_primary = true;
        f.is_target_branch = true;
        f.provider_sandbox = true;
        f.branch = None;
        f.ancestor_of_target = false;
        f.tip_equals_target = true;
        f.tree_clean = false;
        f.live_cwd_pids = vec![1];
        f.held_by_session = true;
        let order = [
            KeepReason::PrimaryCheckout,
            KeepReason::TargetBranch,
            KeepReason::ProviderSandbox,
            KeepReason::DetachedHead,
            KeepReason::NotMerged,
            KeepReason::NoWork,
            KeepReason::Dirty,
            KeepReason::LiveProcess,
            KeepReason::LiveSession,
        ];
        for want in order {
            assert_eq!(decide(&f), PruneDecision::Keep(want));
            match want {
                KeepReason::PrimaryCheckout => f.is_primary = false,
                KeepReason::TargetBranch => f.is_target_branch = false,
                KeepReason::ProviderSandbox => f.provider_sandbox = false,
                KeepReason::DetachedHead => f.branch = Some("b".into()),
                KeepReason::NotMerged => f.ancestor_of_target = true,
                KeepReason::NoWork => f.tip_equals_target = false,
                KeepReason::Dirty => f.tree_clean = true,
                KeepReason::LiveProcess => f.live_cwd_pids.clear(),
                KeepReason::LiveSession => f.held_by_session = false,
            }
        }
        assert!(matches!(decide(&f), PruneDecision::Remove { .. }));
    }

    #[test]
    fn plan_preserves_order_and_counts() {
        let mut dirty = removable();
        dirty.path = "/w/b".into();
        dirty.tree_clean = false;
        let p = plan(vec![removable(), dirty]);
        assert_eq!(p[0].0, "/w/a");
        assert_eq!(p[1].0, "/w/b");
        assert_eq!(counts(&p), (1, 1));
    }

    #[test]
    fn render_and_codes_cover_every_variant() {
        assert_eq!(
            render(
                "/p",
                &PruneDecision::Remove {
                    delete_branch: true
                }
            ),
            "remove /p (and branch)"
        );
        assert_eq!(
            render(
                "/p",
                &PruneDecision::Remove {
                    delete_branch: false
                }
            ),
            "remove /p"
        );
        let all = [
            KeepReason::PrimaryCheckout,
            KeepReason::TargetBranch,
            KeepReason::ProviderSandbox,
            KeepReason::DetachedHead,
            KeepReason::NotMerged,
            KeepReason::NoWork,
            KeepReason::Dirty,
            KeepReason::LiveProcess,
            KeepReason::LiveSession,
        ];
        let mut codes = std::collections::HashSet::new();
        for r in all {
            assert!(codes.insert(r.code()));
            assert!(!r.describe().is_empty());
            assert!(render("/p", &PruneDecision::Keep(r)).contains(r.describe()));
        }
    }
}
