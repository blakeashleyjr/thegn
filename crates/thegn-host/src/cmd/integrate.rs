//! `thegn integrate` — batch-fold queued branches (the fold-actor).
//!
//! Folds branches into the repo's target branch in the object database, landing
//! the clean ones and deferring only the genuine conflicts. One command instead
//! of checking out main and merging each branch by hand.
//!
//! Which branches: those explicitly enqueued (`thegn merge add`), unless
//! `[merge_queue] require_enqueue = false` or `--all` widens it to every eligible
//! worktree branch. "Eligible" means clean and not on the target — a test that
//! cannot tell finished work from a branch you are still building, which is why
//! it is no longer the default.

use crate::integrate::{self, GateOutcome};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::outln;
use thegn_core::util::sh_quote;

pub(crate) fn gate_error_context(
    phase: Option<integrate::GatePhase>,
    class: Option<integrate::GateErrorClass>,
) -> String {
    match (phase, class) {
        (Some(phase), Some(class)) => format!(" ({}/{})", phase.as_str(), class.as_str()),
        _ => String::new(),
    }
}

fn gate_error_line(
    reason: &str,
    phase: Option<integrate::GatePhase>,
    class: Option<integrate::GateErrorClass>,
) -> String {
    let context = gate_error_context(phase, class);
    format!("Gate could NOT RUN{context} — {reason}")
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(12)]
}

fn queue_preparation_hold(error: anyhow::Error, message: &'static str) -> anyhow::Error {
    error.context(crate::public_refusal(message))
}

/// Classify the `rev-parse --verify --quiet refs/heads/<name>` read for a
/// branch `--from` drops: `Some(tip)` when it exists, `None` when it is gone
/// (empty output, or exit 1, which is how `--verify --quiet` reports a missing
/// ref). Every other failure is returned, so the caller fails closed instead of
/// reading "git could not answer" as "branch gone" and skipping the ancestry
/// check.
fn dropped_branch_tip(
    read: Result<String, thegn_core::git_run::GitOutcome>,
) -> Result<Option<String>, thegn_core::git_run::GitOutcome> {
    match read {
        Ok(tip) if !tip.is_empty() => Ok(Some(tip)),
        Ok(_) | Err(thegn_core::git_run::GitOutcome::Exit { code: Some(1), .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The `Resume:` line for an ordered fold that deferred `from`. `--into` is
/// repeated only when the run itself used it: adding it to a plain ordered
/// fold would turn the resumed landing on the configured target into a stack
/// fold with `on_landed` lifecycle handling switched off.
fn resume_hint(order: &str, used_into: bool, push_mode: bool, target: &str, from: &str) -> String {
    let into = if used_into && !push_mode {
        format!(" --into {}", sh_quote(target))
    } else {
        String::new()
    };
    format!(
        "Resume: thegn integrate --order {}{into} --from {}",
        sh_quote(order),
        sh_quote(from)
    )
}

pub(crate) fn integration_outcome(
    report: &integrate::FoldReport,
) -> Option<crate::cmd::session_track::IntegrationOutcome> {
    if report.advanced || !report.landed.is_empty() {
        Some(crate::cmd::session_track::IntegrationOutcome::Landed)
    } else if matches!(
        &report.gate,
        GateOutcome::Failed { .. } | GateOutcome::Errored { .. }
    ) {
        Some(crate::cmd::session_track::IntegrationOutcome::RefusedGate)
    } else {
        None
    }
}

fn integration_worktree(cwd: &Path, repo_root: &Path, into: Option<&str>) -> Option<PathBuf> {
    if let Some(into) = into {
        let pairs = thegn_core::util::worktree_branches(repo_root)?;
        return thegn_core::util::checkouts_of_branch(&pairs, into)
            .into_iter()
            .next()
            .map(PathBuf::from)
            .filter(|path| path.is_dir());
    }
    let root = thegn_core::repo::worktree_root_for_cwd(cwd)?;
    (root != repo_root).then_some(root)
}

/// Flags for `thegn integrate`.
#[derive(clap::Args, Clone, Default)]
pub struct IntegrateArgs {
    /// Print the branches that would be folded and exit, changing nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Fold every eligible worktree branch, not just the queued ones.
    #[arg(long)]
    pub all: bool,
    /// Skip the confirmation prompt (required to fold non-interactively).
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Fold exactly these candidate branches in this order.
    #[arg(long, value_delimiter = ',')]
    pub order: Option<Vec<String>>,
    /// Fold into this existing local branch (requires --order).
    #[arg(long, requires = "order")]
    pub into: Option<String>,
    /// Resume an ordered fold at this branch (requires --order).
    #[arg(long, requires = "order")]
    pub from: Option<String>,
}

pub fn run(cfg: &Config, args: &IntegrateArgs) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let repo_root = integrate::main_checkout(&cwd).context("not inside a git repository")?;
    // THE-515: an ambiguous trusted overlay is refused — never fold under the
    // weaker global gate in its place.
    if let Some(refusal) = cfg.workspace_overlay_refusal(&repo_root) {
        anyhow::bail!("{}: {refusal}", repo_root.display());
    }
    // Resolve the repo's effective `[merge_queue]` FIRST, so `enabled` (and
    // everything below) honors a `[workspace.<slug>]` refinement rather than the
    // bare global table.
    let resolved = cfg.repo_merge_queue(&repo_root);
    if !resolved.enabled {
        outln!(
            "Merge queue disabled. Set `[merge_queue]` `enabled = true` in your config to use it."
        );
        return Ok(());
    }
    // `push` mode lands the sprite's OWN clone and pushes to origin, so it skips
    // the remote-target guard (which otherwise redirects an off-host target to
    // its host). In `route_to_host` mode the fold still runs in the target repo's
    // object store, so a remote target must be folded on its own host.
    let push_mode = resolved.remote_mode == thegn_core::config::MergeRemoteMode::Push;
    {
        let enqueue_guard_required =
            !push_mode && resolved.require_enqueue && !args.all && args.order.is_none();
        let db = Db::open().map_err(|error| {
            if enqueue_guard_required {
                queue_preparation_hold(
                    error,
                    "Merge queue preparation hold: database could not be opened.",
                )
            } else {
                error.context("remote-target guard database unavailable")
            }
        })?;
        let guard = crate::merge_ops::target_guard_for_mode(&db, &repo_root, push_mode)?;
        if let Some(msg) = guard {
            outln!("{msg}");
            return Ok(());
        }
    }
    if args.order.is_none() && (args.into.is_some() || args.from.is_some()) {
        anyhow::bail!("--into and --from require --order");
    }
    let mut mq = resolved;
    if let Some(into) = &args.into {
        if push_mode {
            anyhow::bail!("--into is not available in push mode; target branches are local");
        }
        let local_exists = thegn_core::worktree::branch_exists_checked(&repo_root, into)
            .map_err(anyhow::Error::msg)?;
        let remote_tracking = into.starts_with("refs/remotes/")
            || thegn_core::util::git_ok(
                &repo_root,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/remotes/{into}"),
                ],
            );
        super::integrate_order::validate_into(into, local_exists, remote_tracking)?;
        mq.target_branch = into.clone();
        // A stack fold is not a landing on the configured target, so defer lifecycle filing/removal to the eventual land of B.
        mq.on_landed = thegn_core::config::OnLanded::Off;
    }
    let target = integrate::resolve_target_checked(&mq, &repo_root).map_err(anyhow::Error::msg)?;

    let override_gpg = cfg.repo_git(&repo_root).override_gpg;
    let mut cands = integrate::candidate_branches(&mq, &repo_root, &target)?;
    for s in &cands.skipped_dirty {
        outln!("  • skipped {s} (dirty — set [merge_queue] snapshot_dirty = true to fold it)");
    }

    if let Some(order) = &args.order {
        let candidate_names: Vec<String> = cands
            .branches
            .iter()
            .map(|branch| branch.name.clone())
            .collect();
        let order = if let Some(from) = &args.from {
            let from_index = super::integrate_order::from_index(order, from)?;
            let target_tip = thegn_core::util::git_out_result(
                &repo_root,
                &["rev-parse", &format!("refs/heads/{target}")],
            )
            .map_err(|e| anyhow::anyhow!("could not read the target tip: {e}"))?;
            anyhow::ensure!(
                !target_tip.is_empty(),
                "could not read the target tip: empty"
            );
            for raw_name in &order[..from_index] {
                let name = raw_name.trim();
                let read = thegn_core::util::git_out_result(
                    &repo_root,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{name}"),
                    ],
                );
                // Fail closed: only `--verify --quiet`'s exit 1 means "missing";
                // a timeout or spawn failure must not skip the ancestry check.
                let Some(branch_tip) = dropped_branch_tip(read).map_err(|e| {
                    anyhow::anyhow!(
                        "refusing --from {from}: could not read dropped branch {name}: {e}"
                    )
                })?
                else {
                    outln!("  • {name} already folded (branch gone)");
                    continue;
                };
                if !integrate::candidate_is_ancestor(&repo_root, &branch_tip, &target_tip) {
                    anyhow::bail!(
                        "refusing --from {from}: dropped branch {name} is not already folded into {target}"
                    );
                }
            }
            &order[from_index..]
        } else {
            order.as_slice()
        };
        let indexes = super::integrate_order::ordered_indices(&candidate_names, order)?;
        cands.branches = indexes
            .into_iter()
            .map(|index| cands.branches[index].clone())
            .collect();
    }

    // `--all` is the explicit, per-run opt out of the queue: fold every eligible
    // branch, the pre-`require_enqueue` behavior, without editing config.
    let require_enqueue = mq.require_enqueue && !args.all;
    if require_enqueue && args.order.is_none() {
        let db = Db::open().map_err(|error| {
            queue_preparation_hold(
                error,
                "Merge queue preparation hold: database could not be opened.",
            )
        })?;
        let enqueued = integrate::enqueued_worktrees(&db, &target);
        let held = integrate::apply_enqueue_guard(&mut cands, enqueued).map_err(|error| {
            queue_preparation_hold(
                error,
                "Merge queue preparation hold: queue entries could not be read.",
            )
        })?;
        if !held.is_empty() {
            outln!(
                "  • not queued, left alone: {} ({} branch(es))",
                held.join(", "),
                held.len()
            );
        }
    }

    if cands.branches.is_empty() {
        outln!("Nothing to integrate into {target}.");
        if require_enqueue {
            outln!(
                "  Queue a branch with `thegn merge add` (or `--all`), or fold every\n  \
                 eligible branch this once with `thegn integrate --all`."
            );
        }
        return Ok(());
    }

    // The plan is printed BEFORE anything is folded, always — a dry run just
    // stops here. Naming each branch is the point: the failure this guards is
    // "I did not know that worktree counted as eligible".
    outln!(
        "{} {} branch(es) into {target}{}:",
        if args.dry_run {
            "Would fold"
        } else {
            "Folding"
        },
        cands.branches.len(),
        if mq.gate_on && !mq.gate_command.trim().is_empty() {
            format!(" (gate: {})", mq.gate_command)
        } else {
            " (no gate — branches will be held unless a trusted attestation matches)".to_string()
        }
    );
    for b in &cands.branches {
        outln!(
            "    {}{}",
            b.name,
            if cands.pending_snapshots.contains(&b.name) {
                " (dirty; snapshot only after confirmation)"
            } else {
                ""
            }
        );
    }
    if args.dry_run {
        outln!(
            "Dry run — no candidate snapshots, folds or queue changes. State initialization may occur."
        );
        return Ok(());
    }
    // Advancing the target and committing selected dirty snapshots are writes
    // that require confirmation. Cleanup is a separate explicit action; this
    // command does not expire historical worktrees or delete their branches.
    // Non-interactive callers must say `--yes` rather than silently confirming.
    if !args.yes {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            anyhow::bail!(
                "Refusing to fold non-interactively without `--yes`; use `--dry-run` to preview or `--yes` to proceed."
            );
        }
        if !super::confirm(&format!(
            "Fold {} branch(es) into {target}?",
            cands.branches.len()
        )) {
            outln!("Aborted — nothing folded.");
            return Ok(());
        }
    }

    let guard = crate::platform::InterruptGuard::install();
    let _scope = crate::fold_cancel::scope(move || guard.fired());
    let report =
        integrate::run_selected_fold(&mq, &repo_root, &cands, override_gpg, args.order.is_some())?;
    // Explicit integration authorizes the listed candidates, not expiry of
    // unrelated historical worktrees. Cleanup remains an explicit sweep action.

    for l in &report.landed {
        outln!("  ✓ landed {} → {}", l.branch, short(&l.commit));
    }
    for prepared in &report.prepared {
        outln!("  • held {} (prepared only; not landed)", prepared.branch);
    }
    for branch in &report.unprepared {
        outln!("  • held {branch} (fold preparation unavailable; not landed)");
    }
    for d in &report.deferred {
        if d.gate_failed {
            outln!(
                "  ✗ {} held back — breaks the build (gate offender)",
                d.branch
            );
        } else {
            outln!(
                "  ✗ {} deferred — conflicts: {}",
                d.branch,
                d.paths.join(", ")
            );
            if let Some(reason) = &d.driver_refusal {
                outln!("    {reason}");
            }
        }
    }
    if let Some(deferred) = report.deferred.first()
        && let Some(order) = &args.order
    {
        let ordered = cands
            .branches
            .iter()
            .map(|branch| branch.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let order = if order.is_empty() {
            ordered
        } else {
            order.join(",")
        };
        outln!(
            "{}",
            resume_hint(
                &order,
                args.into.is_some(),
                push_mode,
                &target,
                &deferred.branch
            )
        );
    }
    match &report.gate {
        GateOutcome::Passed => {
            outln!("Gate passed.");
            if !integrate::gate_isolated(mq.gate_sandbox) {
                outln!("{}", integrate::UNTRUSTED_GATE_LABEL);
            }
        }
        GateOutcome::Failed { offender } => {
            match offender {
                Some(b) => {
                    outln!("Gate failed — isolated {b}; {target} not advanced by this fold.")
                }
                None => outln!("Gate failed — {target} not advanced by this fold."),
            }
            if !integrate::gate_isolated(mq.gate_sandbox) {
                outln!("{}", integrate::UNTRUSTED_GATE_LABEL);
            }
        }
        GateOutcome::Errored {
            reason,
            phase,
            class,
        } => {
            if *class == Some(integrate::GateErrorClass::Cancelled) {
                outln!("Integration cancelled; {target} not advanced. No branch was blamed.");
            } else {
                // Not a verdict about any branch — say so, and say what to fix.
                let line = gate_error_line(reason, *phase, *class);
                outln!("{line}; {target} not advanced by this fold.");
                outln!("  No branch was blamed. Check `[merge_queue] gate_command`");
                outln!("  and `gate_setup_command` — the gate worktree is a bare");
                outln!("  checkout with no dependencies installed.");
            }
        }
        GateOutcome::Skipped => {}
    }
    if !report.diagnostics.is_empty() {
        outln!("{}", report.diagnostics);
    }
    if let Some(error) = &report.bookkeeping_error {
        outln!("Queue bookkeeping failed (Git outcome unchanged): {error}");
    }
    if report.advanced {
        let retried = if report.cas_attempts > 1 {
            format!(
                " ({} CAS attempts — {target} moved under the fold)",
                report.cas_attempts
            )
        } else {
            String::new()
        };
        outln!(
            "{target} advanced {} → {}{retried}.",
            short(&report.original),
            short(&report.final_tip)
        );
        crate::integrate::report_resyncs(&target, &report.resyncs);
    } else {
        outln!(
            "{target} not advanced by this fold (starting tip {}).",
            short(&report.original)
        );
    }
    let tracking_worktree = integration_worktree(&cwd, &repo_root, args.into.as_deref());
    if args.order.is_some()
        && let Some(into) = args.into.as_deref()
    {
        let state = if let Some(deferred) = report.deferred.first() {
            super::integrate_order::FoldState::Deferred(deferred.branch.clone())
        } else if matches!(
            &report.gate,
            GateOutcome::Failed { .. } | GateOutcome::Errored { .. }
        ) {
            super::integrate_order::FoldState::GateFailed
        } else {
            super::integrate_order::FoldState::Other
        };
        if let Some(hint) =
            super::integrate_order::fixup_hint(into, tracking_worktree.as_deref(), state)
        {
            outln!("{hint}");
        }
    }
    if let Some(outcome) = integration_outcome(&report)
        && let Some(worktree) = tracking_worktree.as_ref()
        && let Some(label) = worktree.file_name().and_then(|name| name.to_str())
    {
        let tracking = Db::open().and_then(|db| {
            crate::cmd::session_track::track_integration(
                &db,
                worktree.to_string_lossy().as_ref(),
                label,
                "integrate",
                outcome,
            )
        });
        if let Err(error) = tracking {
            outln!("! integration tracking unavailable: {error}");
        }
    }
    // push mode: converge by pushing the advanced target to origin.
    if push_mode && report.advanced {
        match crate::merge_ops::push_target(&repo_root, &target) {
            Ok(()) => outln!("Pushed {target} to origin."),
            Err(e) => {
                outln!("Push failed — {target} advanced locally but NOT on origin: {e}");
                return Err(e);
            }
        }
    }
    report.request_result()
}

#[cfg(test)]
mod truth_surface_tests {
    use super::*;

    #[test]
    fn queue_preparation_errors_use_the_public_hold_message() {
        let message = "Merge queue preparation hold: queue entries could not be read.";
        let error = queue_preparation_hold(anyhow::anyhow!("sqlite read detail"), message);

        assert_eq!(crate::user_error_message(&error), message);
        assert!(format!("{error:#}").contains("sqlite read detail"));
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).into()).collect()
    }

    fn report(
        advanced: bool,
        landed: Vec<integrate::LandedReport>,
        gate: GateOutcome,
    ) -> integrate::FoldReport {
        integrate::FoldReport {
            target_branch: "main".into(),
            original: "base".into(),
            final_tip: "tip".into(),
            advanced,
            landed,
            gated_sources: Vec::new(),
            prepared: Vec::new(),
            unprepared: Vec::new(),
            deferred: Vec::new(),
            gate,
            diagnostics: String::new(),
            bookkeeping_error: None,
            cas_attempts: 0,
            resyncs: Vec::new(),
        }
    }

    #[test]
    fn integration_outcome_maps_fold_report_fields_without_running_a_fold() {
        assert_eq!(
            integration_outcome(&report(true, Vec::new(), GateOutcome::Passed)),
            Some(crate::cmd::session_track::IntegrationOutcome::Landed)
        );
        assert_eq!(
            integration_outcome(&report(
                false,
                vec![integrate::LandedReport {
                    branch: "lane-a".into(),
                    commit: "tip".into(),
                }],
                GateOutcome::Passed,
            )),
            Some(crate::cmd::session_track::IntegrationOutcome::Landed)
        );
        assert_eq!(
            integration_outcome(&report(
                false,
                Vec::new(),
                GateOutcome::Failed { offender: None },
            )),
            Some(crate::cmd::session_track::IntegrationOutcome::RefusedGate)
        );
        assert_eq!(
            integration_outcome(&report(
                false,
                Vec::new(),
                GateOutcome::Errored {
                    reason: "unavailable".into(),
                    phase: None,
                    class: None,
                },
            )),
            Some(crate::cmd::session_track::IntegrationOutcome::RefusedGate)
        );
        assert_eq!(
            integration_outcome(&report(false, Vec::new(), GateOutcome::Skipped)),
            None
        );
    }

    #[test]
    fn ordered_selection_replaces_candidate_order() {
        assert_eq!(
            super::super::integrate_order::ordered_indices(
                &names(&["first", "second", "third"]),
                &names(&["third", "first"]),
            )
            .unwrap(),
            [2, 0]
        );
    }

    #[test]
    fn ordered_selection_lists_all_unknown_names() {
        let error = super::super::integrate_order::ordered_indices(
            &names(&["first", "second"]),
            &names(&["missing", "also-missing"]),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            "unknown branch name(s): missing, also-missing; candidates: first, second"
        );
    }

    #[test]
    fn into_validation_and_from_slice_are_pure() {
        assert!(super::super::integrate_order::validate_into("origin/main", true, true).is_err());
        assert!(super::super::integrate_order::validate_into("main", true, false).is_ok());
        let names = names(&["first", "second", "third"]);
        let from = super::super::integrate_order::from_index(&names, "second").unwrap();
        assert_eq!(
            names[from..].iter().map(String::as_str).collect::<Vec<_>>(),
            ["second", "third"]
        );
    }

    #[test]
    fn gate_error_line_renders_phase_and_class() {
        let line = gate_error_line(
            "unavailable",
            Some(integrate::GatePhase::Setup),
            Some(integrate::GateErrorClass::SetupFailed),
        );
        assert_eq!(
            line,
            "Gate could NOT RUN (setup/setup_failed) — unavailable"
        );
        assert_eq!(gate_error_context(None, None), "");
    }

    #[test]
    fn fold_request_result_preserves_gate_phase_and_class() {
        let report = integrate::FoldReport {
            target_branch: "main".into(),
            original: "base".into(),
            final_tip: "base".into(),
            advanced: false,
            landed: Vec::new(),
            gated_sources: Vec::new(),
            prepared: Vec::new(),
            unprepared: Vec::new(),
            deferred: Vec::new(),
            gate: GateOutcome::Errored {
                reason: "setup command failed".into(),
                phase: Some(integrate::GatePhase::Setup),
                class: Some(integrate::GateErrorClass::SetupFailed),
            },
            diagnostics: String::new(),
            bookkeeping_error: None,
            cas_attempts: 0,
            resyncs: Vec::new(),
        };
        let error = report.request_result().unwrap_err().to_string();
        assert!(error.contains("setup/setup_failed"), "{error}");

        let mut cas_report = report;
        cas_report.gate = GateOutcome::Errored {
            reason: "CAS retry budget exhausted".into(),
            phase: None,
            class: None,
        };
        let error = cas_report.request_result().unwrap_err().to_string();
        assert!(error.contains("CAS retry budget exhausted"));
        assert!(!error.contains('('), "{error}");
    }

    #[test]
    fn resume_hint_repeats_into_only_when_the_run_used_it() {
        assert_eq!(
            resume_hint("a,b", false, false, "main", "b"),
            "Resume: thegn integrate --order a,b --from b",
            "a plain ordered fold must resume as a landing on the configured target"
        );
        assert_eq!(
            resume_hint("a,b", true, false, "stack", "b"),
            "Resume: thegn integrate --order a,b --into stack --from b"
        );
        assert_eq!(
            resume_hint("a,b", true, true, "main", "b"),
            "Resume: thegn integrate --order a,b --from b"
        );
        assert_eq!(
            resume_hint("a, b", true, false, "stack; echo unsafe", "feature branch"),
            "Resume: thegn integrate --order 'a, b' --into 'stack; echo unsafe' --from 'feature branch'"
        );
    }

    #[test]
    fn dropped_branch_tip_fails_closed_on_anything_but_missing() {
        use thegn_core::git_run::GitOutcome;
        assert_eq!(
            dropped_branch_tip(Ok("abc123".into())).unwrap(),
            Some("abc123".to_string())
        );
        assert_eq!(dropped_branch_tip(Ok(String::new())).unwrap(), None);
        assert_eq!(
            dropped_branch_tip(Err(GitOutcome::Exit {
                code: Some(1),
                stderr_tail: String::new(),
            }))
            .unwrap(),
            None
        );
        assert!(matches!(
            dropped_branch_tip(Err(GitOutcome::Exit {
                code: Some(128),
                stderr_tail: "fatal".into(),
            })),
            Err(GitOutcome::Exit {
                code: Some(128),
                ..
            })
        ));
        assert!(matches!(
            dropped_branch_tip(Err(GitOutcome::Timeout)),
            Err(GitOutcome::Timeout)
        ));
    }
}
