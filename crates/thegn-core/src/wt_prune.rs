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
//! 4. [`KeepReason::Locked`] — Git has locked the worktree.
//! 5. [`KeepReason::DetachedHead`] — no branch to prove merged.
//! 6. [`KeepReason::NotMerged`] — the branch is not accepted by the selected
//!    mode: ancestor of the target (including a `--contained` branch),
//!    ancestor of a selected `--merged-into` base, or, with `--cherry`,
//!    patch-equivalent or empty (or Git could not say).
//! 7. [`KeepReason::NoWork`] — the branch tip equals the target tip, it is not
//!    merged into a selected `--merged-into` base, and `--cherry` is not
//!    enabled with the branch classified as empty.
//! 8. [`KeepReason::Dirty`] — uncommitted or untracked files other than
//!    explicitly ignored untracked `.thegn/` metadata.
//! 9. [`KeepReason::QueuedLane`] — a queued or running fleet lane uses it.
//! 10. [`KeepReason::MergeQueueRow`] — it has a merge-queue row.
//! 11. [`KeepReason::LiveProcess`] — a process has its cwd inside the worktree.
//! 12. [`KeepReason::InFlight`] — held by a live session, active dispatch,
//!     or explicitly pinned lane.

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
    /// Git has locked this worktree against removal.
    pub locked: bool,
    /// The branch is an ancestor of the target (unknown counts as `false`).
    pub ancestor_of_target: bool,
    /// The branch is an ancestor of at least one explicitly selected base.
    pub merged_into_any: bool,
    /// Every unique commit has an equivalent patch in the target.
    pub patch_equivalent: bool,
    /// The branch has no commits beyond the target.
    pub empty: bool,
    /// Allow patch-equivalent and empty branches in addition to ancestors.
    pub cherry_enabled: bool,
    /// The branch tip is the very commit the target points at.
    pub tip_equals_target: bool,
    /// No user changes remain after ignoring `.thegn/` metadata.
    pub tree_clean: bool,
    /// The only remaining dirt is inside the worktree's `.thegn/` metadata.
    pub only_thegn_dirty: bool,
    /// First path reported as dirty, for explaining a refusal.
    pub dirty_path: Option<String>,
    /// Pids whose cwd lies inside the worktree.
    pub live_cwd_pids: Vec<u32>,
    /// Held by a running session or an active queue row.
    pub held_by_session: bool,
    /// A queued or running fleet lane refers to this worktree.
    pub queued_or_running_lane: bool,
    /// A merge-queue row refers to this worktree, regardless of status.
    pub merge_queue_row: bool,
    /// Bound to a provider sandbox, which prune never destroys.
    pub provider_sandbox: bool,
}

/// Return the first status path that should keep a worktree from pruning.
/// Only explicitly ignored untracked files inside the root metadata directory
/// are disposable; tracked changes and every other path remain dirty.
pub fn status_dirty_path(status: &str, ignore_thegn_metadata: bool) -> Option<String> {
    let Some(entries) = parse_status(status) else {
        return Some("[malformed Git status]".to_string());
    };
    entries.into_iter().find_map(|(code, path)| {
        if ignore_thegn_metadata && code == "??" && path.starts_with(".thegn/") {
            None
        } else {
            Some(path)
        }
    })
}

/// Whether a raw porcelain v1 `-z` status stream is structurally valid.
pub fn status_is_well_formed(status: &str) -> bool {
    parse_status(status).is_some()
}

/// Whether the status output contains dirt and every changed path is under
/// the worktree's own `.thegn/` metadata directory.
pub fn only_thegn_dirt(status: &str, ignore_thegn_metadata: bool) -> bool {
    if !ignore_thegn_metadata {
        return false;
    }
    let Some(entries) = parse_status(status) else {
        return false;
    };
    if entries.is_empty() {
        return false;
    }
    for (code, path) in entries {
        if code != "??" {
            return false;
        }
        if !path.starts_with(".thegn/") {
            return false;
        }
    }
    true
}

/// Parse porcelain status records, preserving path whitespace. In `-z` mode
/// rename and copy records carry a second source path.
fn parse_status(status: &str) -> Option<Vec<(&str, String)>> {
    if status.is_empty() {
        return Some(Vec::new());
    }
    let content = status.strip_suffix('\0')?;
    if content.is_empty() {
        return None;
    }
    let mut records = Vec::new();
    let mut fields = content.split('\0');
    while let Some(record) = fields.next() {
        if record.is_empty() {
            return None;
        }
        let bytes = record.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            return None;
        }
        let code = record.get(..2)?;
        if !code.bytes().all(|byte| b" MADRCTU?!".contains(&byte)) {
            return None;
        }
        let path = record.get(3..)?.to_string();
        if path.is_empty() {
            return None;
        }
        if code.bytes().any(|byte| matches!(byte, b'R' | b'C')) {
            let source = fields.next()?;
            if source.is_empty() {
                return None;
            }
        }
        records.push((code, path));
    }
    Some(records)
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
    QueuedLane,
    MergeQueueRow,
    LiveProcess,
    LiveSession,
    InFlight,
    ProviderSandbox,
    Locked,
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
            Self::QueuedLane => "queued-lane",
            Self::MergeQueueRow => "merge-queue-row",
            Self::LiveProcess => "live-process",
            Self::LiveSession => "live-session",
            Self::InFlight => "in-flight",
            Self::ProviderSandbox => "provider-sandbox",
            Self::Locked => "locked",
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
            Self::QueuedLane => "used by a queued or running lane",
            Self::MergeQueueRow => "has a merge-queue row",
            Self::LiveProcess => "a process is running inside it",
            Self::LiveSession => "held by a live session or pinned dispatch",
            Self::InFlight => "held by a live session or active dispatch",
            Self::ProviderSandbox => {
                "bound to a provider sandbox: `thegn land --release-sandbox` or `thegn env down --worktree <wt>` first (prune never destroys a sandbox)"
            }
            Self::Locked => "locked in Git",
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
    if f.locked {
        return PruneDecision::Keep(Locked);
    }
    if f.branch.as_deref().is_none_or(str::is_empty) {
        return PruneDecision::Keep(DetachedHead);
    }
    if !f.ancestor_of_target
        && !f.merged_into_any
        && !(f.cherry_enabled && (f.patch_equivalent || f.empty))
    {
        return PruneDecision::Keep(NotMerged);
    }
    if f.tip_equals_target && !f.merged_into_any && !(f.cherry_enabled && f.empty) {
        return PruneDecision::Keep(NoWork);
    }
    if !f.tree_clean && !f.only_thegn_dirty {
        return PruneDecision::Keep(Dirty);
    }
    if f.queued_or_running_lane {
        return PruneDecision::Keep(QueuedLane);
    }
    if f.merge_queue_row {
        return PruneDecision::Keep(MergeQueueRow);
    }
    if !f.live_cwd_pids.is_empty() {
        return PruneDecision::Keep(LiveProcess);
    }
    if f.held_by_session {
        return PruneDecision::Keep(InFlight);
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
            locked: false,
            ancestor_of_target: true,
            merged_into_any: false,
            patch_equivalent: false,
            empty: false,
            cherry_enabled: false,
            tip_equals_target: false,
            tree_clean: true,
            only_thegn_dirty: false,
            dirty_path: None,
            live_cwd_pids: vec![],
            held_by_session: false,
            queued_or_running_lane: false,
            merge_queue_row: false,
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
    fn active_dispatch_keeps_a_merged_clean_worktree_as_in_flight() {
        let mut facts = removable();
        facts.held_by_session = true;
        assert_eq!(decide(&facts), PruneDecision::Keep(KeepReason::InFlight));
    }

    #[test]
    fn status_dirty_path_preserves_blank_index_column_and_path_start() {
        // A blank status column must not be confused with a leading path byte.
        assert_eq!(
            status_dirty_path(" M src/lib.rs\0?? notes.txt\0", true).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            status_dirty_path("D  gone.txt\0", true).as_deref(),
            Some("gone.txt")
        );
        // Untrimmed and staged shapes are unchanged.
        assert_eq!(
            status_dirty_path(" M src/lib.rs\0", true).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            status_dirty_path("M  staged.rs\0", true).as_deref(),
            Some("staged.rs")
        );
        assert_eq!(
            status_dirty_path("MM both.rs\0", true).as_deref(),
            Some("both.rs")
        );
    }

    #[test]
    fn status_dirty_path_ignores_raw_untracked_thegn_metadata() {
        let status = "?? .thegn/café.json\0?? .thegn/a\tb\0";
        assert_eq!(status_dirty_path(status, true), None);
        // `-z` leaves quotes in filenames literal, so this is another root path.
        assert_eq!(
            status_dirty_path("?? \".thegn/user-data\0", true).as_deref(),
            Some("\".thegn/user-data")
        );
        assert!(!only_thegn_dirt("?? \".thegn/user-data\0", true));
    }

    #[test]
    fn merged_into_any_selected_base_is_removable() {
        let mut facts = removable();
        facts.ancestor_of_target = false;
        facts.merged_into_any = true;
        assert!(matches!(decide(&facts), PruneDecision::Remove { .. }));
    }

    #[test]
    fn no_work_exemptions_match_module_docs() {
        // Tip equal to the target: kept without cherry, even when the merge
        // class is empty.
        let mut f = removable();
        f.tip_equals_target = true;
        f.empty = true;
        assert_eq!(decide(&f), PruneDecision::Keep(KeepReason::NoWork));
        // Cherry mode exempts only an empty branch.
        f.cherry_enabled = true;
        assert!(matches!(decide(&f), PruneDecision::Remove { .. }));
        f.empty = false;
        assert_eq!(decide(&f), PruneDecision::Keep(KeepReason::NoWork));
        // A selected `--merged-into` base exempts it regardless of cherry.
        f.cherry_enabled = false;
        f.merged_into_any = true;
        assert!(matches!(decide(&f), PruneDecision::Remove { .. }));
    }

    #[test]
    fn prune_help_and_module_docs_describe_eligibility_modes() {
        let help = include_str!("../../../docs/help/workspaces-and-worktrees.md")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let module_docs = include_str!("wt_prune.rs")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        assert!(help.contains(
            "--contained` also accepts branches whose changes are already present"
        ));
        assert!(help.contains("unless it is merged into a selected `--merged-into` base"));
        assert!(help.contains("--cherry` is enabled and classifies it as `empty`"));
        assert!(module_docs.contains("including a `--contained` branch"));
        assert!(module_docs.contains("merged into a selected `--merged-into` base"));
        assert!(module_docs.contains("enabled with the branch classified as empty"));
    }

    #[test]
    fn plan_removes_worktree_with_only_thegn_metadata_untracked() {
        let status = "?? .thegn/state.json\0?? .thegn/cache/item\0";
        let dirty_path = status_dirty_path(status, true);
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
        let dirty_path = status_dirty_path("?? user-data.txt\0", true);
        assert_eq!(dirty_path.as_deref(), Some("user-data.txt"));
        assert_eq!(
            status_dirty_path(" M .thegn/state.json\0", true).as_deref(),
            Some(".thegn/state.json")
        );
        assert!(!only_thegn_dirt(" M .thegn/state.json\0", true));
        let mut facts = removable();
        facts.tree_clean = dirty_path.is_none();
        facts.dirty_path = dirty_path;
        assert_eq!(facts.dirty_path.as_deref(), Some("user-data.txt"));
        assert_eq!(
            plan(vec![facts])[0].1,
            PruneDecision::Keep(KeepReason::Dirty)
        );
    }

    #[test]
    fn tracked_and_untracked_metadata_dirt_is_separately_identified() {
        assert!(only_thegn_dirt(
            "?? .thegn/state.json\0?? .thegn/cache/item\0",
            true
        ));
        assert!(!only_thegn_dirt(
            " M .thegn/state.json\0?? user-data.txt\0",
            true
        ));
        assert!(!only_thegn_dirt("", true));
        let mut facts = removable();
        facts.tree_clean = false;
        facts.only_thegn_dirty = true;
        assert!(matches!(decide(&facts), PruneDecision::Remove { .. }));
    }

    #[test]
    fn nul_porcelain_checks_each_path_and_requires_metadata_opt_in() {
        let metadata = "?? .thegn/state.json\0";
        assert_eq!(status_dirty_path(metadata, true), None);
        assert_eq!(
            status_dirty_path(metadata, false).as_deref(),
            Some(".thegn/state.json")
        );
        assert_eq!(
            status_dirty_path("R  .thegn/new\0.thegn/old\0", true),
            Some(".thegn/new".into())
        );
    }

    #[test]
    fn nul_porcelain_preserves_blank_index_column_and_path_whitespace() {
        assert_eq!(
            status_dirty_path(" M leading and trailing \0", true).as_deref(),
            Some("leading and trailing ")
        );
        assert_eq!(
            status_dirty_path("??  leading-space\0", true).as_deref(),
            Some(" leading-space")
        );
    }

    #[test]
    fn nul_porcelain_rename_and_copy_report_destination_and_consume_source() {
        assert_eq!(
            status_dirty_path("R  new name\0old name\0", true).as_deref(),
            Some("new name")
        );
        assert_eq!(
            status_dirty_path("C  copied file\0source file\0", true).as_deref(),
            Some("copied file")
        );
        assert!(status_is_well_formed(
            "R  new name\0old name\0?? next record\0"
        ));
        assert!(status_is_well_formed(
            "C  copied file\0source file\0?? next record\0"
        ));
        assert!(status_is_well_formed("RC new\0old\0?? next record\0"));
        assert_eq!(
            status_dirty_path("RM new\0old\0?? next\0", true).as_deref(),
            Some("new")
        );
        assert_eq!(
            status_dirty_path(" T link\0", true).as_deref(),
            Some("link")
        );
        assert_eq!(
            status_dirty_path(" C copy\0source\0", true).as_deref(),
            Some("copy")
        );
    }

    #[test]
    fn nul_porcelain_missing_rename_or_copy_source_is_malformed_and_dirty() {
        assert_eq!(
            status_dirty_path("R  new name\0", true).as_deref(),
            Some("[malformed Git status]")
        );
        assert_eq!(
            status_dirty_path("C  copied file\0", true).as_deref(),
            Some("[malformed Git status]")
        );
        assert_eq!(
            status_dirty_path("?? first\0\0?? second\0", true).as_deref(),
            Some("[malformed Git status]")
        );
        assert!(!only_thegn_dirt("R  .thegn/new\0", true));
    }

    #[test]
    fn nul_porcelain_lone_delimiter_is_malformed_and_dirty() {
        assert!(!status_is_well_formed("\0"));
        assert_eq!(
            status_dirty_path("\0", true).as_deref(),
            Some("[malformed Git status]")
        );
        assert!(status_is_well_formed(""));
        assert_eq!(status_dirty_path("", true), None);
    }

    #[test]
    fn nul_porcelain_rejects_unterminated_metadata_and_empty_rename_sources() {
        assert_eq!(
            status_dirty_path("?? .thegn/a\0?? .thegn/b", true).as_deref(),
            Some("[malformed Git status]")
        );
        assert!(!only_thegn_dirt("?? .thegn/a\0?? .thegn/b", true));
        assert_eq!(
            status_dirty_path("R  new\0\0", true).as_deref(),
            Some("[malformed Git status]")
        );
        assert!(!status_is_well_formed("R  new\0\0"));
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
            (Box::new(|f| f.locked = true), KeepReason::Locked),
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
                Box::new(|f| f.queued_or_running_lane = true),
                KeepReason::QueuedLane,
            ),
            (
                Box::new(|f| f.merge_queue_row = true),
                KeepReason::MergeQueueRow,
            ),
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
        f.locked = true;
        f.provider_sandbox = true;
        f.branch = None;
        f.ancestor_of_target = false;
        f.tip_equals_target = true;
        f.tree_clean = false;
        f.queued_or_running_lane = true;
        f.merge_queue_row = true;
        f.live_cwd_pids = vec![1];
        f.held_by_session = true;
        let order = [
            KeepReason::PrimaryCheckout,
            KeepReason::TargetBranch,
            KeepReason::ProviderSandbox,
            KeepReason::Locked,
            KeepReason::DetachedHead,
            KeepReason::NotMerged,
            KeepReason::NoWork,
            KeepReason::Dirty,
            KeepReason::QueuedLane,
            KeepReason::MergeQueueRow,
            KeepReason::LiveProcess,
            KeepReason::LiveSession,
        ];
        for want in order {
            assert_eq!(decide(&f), PruneDecision::Keep(want));
            match want {
                KeepReason::PrimaryCheckout => f.is_primary = false,
                KeepReason::TargetBranch => f.is_target_branch = false,
                KeepReason::Locked => f.locked = false,
                KeepReason::ProviderSandbox => f.provider_sandbox = false,
                KeepReason::DetachedHead => f.branch = Some("b".into()),
                KeepReason::NotMerged => f.ancestor_of_target = true,
                KeepReason::NoWork => f.tip_equals_target = false,
                KeepReason::Dirty => f.tree_clean = true,
                KeepReason::QueuedLane => f.queued_or_running_lane = false,
                KeepReason::MergeQueueRow => f.merge_queue_row = false,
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
            KeepReason::Locked,
            KeepReason::ProviderSandbox,
            KeepReason::DetachedHead,
            KeepReason::NotMerged,
            KeepReason::NoWork,
            KeepReason::Dirty,
            KeepReason::QueuedLane,
            KeepReason::MergeQueueRow,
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
