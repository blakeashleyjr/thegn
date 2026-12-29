//! Reap policy — deciding what an *active roster row whose worker is gone*
//! actually is.
//!
//! # The gap this closes
//!
//! A dispatch row's `status` says what a supervisor last recorded. It does not
//! say whether anyone is still working. When those two drift apart the roster
//! stops describing reality, and on 2026-08-29 that drift reached 121 rows: the
//! supervisor counted live daemon sessions for capacity, every finished worker
//! looked like a free slot, and the pipeline re-dispatched into rows that were
//! already done.
//!
//! Reconciling it by hand takes three joins a person has to remember to do:
//! the roster, the daemon's live sessions, and the filesystem/git state of each
//! row's artifact. During the 2026-08-30 drain the supervisor performed that
//! join roughly fifteen times, once per silently-dead worker. This module is
//! that join, written down.
//!
//! # What it does and does not decide
//!
//! It classifies. It does not act, and it deliberately cannot close a row on
//! its own: [`ReapVerdict::CloseDone`] is a *recommendation* the caller applies
//! through the normal gated `set-status`, and the one genuinely ambiguous case
//! ([`ReapVerdict::NeedsDecision`]) is handed back to a human rather than
//! guessed at. That boundary is the same "structure, not judgment" line the
//! rest of the pipeline surface holds.
//!
//! Pure: rows and facts in, verdicts out. No daemon, no filesystem, no clock
//! beyond the one the caller passes.

use crate::issue::AgentDispatch;

/// What the caller has already established about one row's world.
///
/// The facts a roster row cannot answer about itself: whether its worker is
/// still alive, and whether its promised artifact actually exists in git.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReapFacts {
    /// Whether the worker's liveness is positively known.
    pub worker: WorkerLiveness,
    /// The row's artifact exists under its worktree.
    pub artifact_exists: bool,
    /// The artifact is committed in `HEAD` and unchanged at that path.
    pub artifact_tracked: bool,
    /// A required artifact-specific Git probe failed, so a negative
    /// `artifact_tracked` value is unobservable rather than definitive.
    pub artifact_probe_unknown: bool,
    /// The enclosing HEAD/artifact snapshot changed during observation.
    pub artifact_snapshot_moved: bool,
    /// The stage row points to its canonical, non-empty artifact. Plain rows remain valid.
    pub artifact_ok: bool,
    /// The row carries a worker report.
    pub report_present: bool,
    /// The already-parsed report verdict.
    pub report_verdict: crate::pipeline_report::Verdict,
    /// PASS reports carry a meaningful successful gate citation.
    pub report_gate_valid: bool,
    /// The clean-worktree probe failed, so its state is unknown.
    pub worktree_unknown: bool,
    /// The row's latest trusted gate attestation is satisfied for its current HEAD.
    pub trusted_gate_ok: bool,
}

/// What the caller can establish about a worker from the relevant daemon's
/// verified live roster and durable exit stamp. Missing or unverified roster
/// evidence is unknown, never proof of exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerLiveness {
    /// The row's session is present in the daemon's live set.
    Live,
    /// The row has a durable exit stamp, or its session is confirmed absent
    /// from the relevant daemon's verified live roster.
    Exited,
    /// Neither liveness nor an exit stamp could be established.
    Unknown,
}

/// What a daemon may conclude from the epoch recorded on an active, unexited
/// run (THE-4042).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochVerdict {
    /// Live, hosted by this or another running daemon, or its host is unknown.
    Keep,
    /// The calling daemon holds the session and no epoch is recorded yet.
    Claim,
    /// The daemon that hosted the run is gone, and its sessions with it.
    Orphaned,
}

/// Classify a run by the daemon epoch recorded on it.
///
/// A session present in the caller's live set is live whatever the epoch says.
/// An absent session proves an exit only when the recorded epoch belongs to
/// neither the caller nor another running daemon: a daemon's sessions cannot
/// outlive its process. A run without an epoch (from before the column, or
/// hosted by a UI process) stays unknown and is never treated as gone.
pub fn classify_epoch(
    epoch: Option<&str>,
    own_epoch: &str,
    live_epochs: &std::collections::HashSet<String>,
    session_live: bool,
) -> EpochVerdict {
    match epoch {
        None if session_live => EpochVerdict::Claim,
        Some(epoch) if !session_live && epoch != own_epoch && !live_epochs.contains(epoch) => {
            EpochVerdict::Orphaned
        }
        None | Some(_) => EpochVerdict::Keep,
    }
}

/// What the row should become.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReapVerdict {
    /// A worker is still running here. Leave it alone.
    Live,
    /// Liveness is unavailable or has no durable exit evidence. Leave the
    /// row occupying its slot and ask the operator to retry or reconcile it.
    Unknown {
        /// Operator-facing explanation and next step.
        why: &'static str,
    },
    /// The row is already terminal; nothing to reap.
    Closed,
    /// Worker gone, artifact committed, report filed, and the trusted gate
    /// attestation satisfies current HEAD. `set-status done` will pass unforced.
    ///
    /// Also a [plain run](is_plain_run) whose worker exited 0: it promised no
    /// handoff, so its exit code is the whole result.
    CloseDone,
    /// Worker gone and the artifact was never committed. There is no handoff,
    /// so the stage did not complete. Safe to record as failed with a reason.
    MarkFailed {
        /// Operator-facing reason, suitable for the row's note verbatim.
        why: &'static str,
    },
    /// A [plain run](is_plain_run) whose worker is gone with no observed exit
    /// code (typically a daemon restart). Nothing says whether it succeeded, so
    /// it is parked in `waiting_human` with the reason rather than failed.
    Park {
        /// Operator-facing reason, suitable for the row's note verbatim.
        why: &'static str,
    },
    /// Worker gone, artifact committed, but **no report**. The work is real and
    /// in git, yet the contract the done-gate enforces was not completed.
    ///
    /// This is deliberately not auto-closed. Closing it means either forcing
    /// past the gate or fabricating a report, and both are decisions a person
    /// should make with the artifact in front of them. Reaping surfaces it;
    /// judgement stays outside.
    NeedsDecision {
        /// Why it cannot be closed automatically.
        why: &'static str,
    },
}

impl ReapVerdict {
    /// Whether this verdict asks the caller to change the row.
    pub fn is_actionable(&self) -> bool {
        matches!(
            self,
            Self::CloseDone | Self::MarkFailed { .. } | Self::Park { .. }
        )
    }

    /// A short token for tables and `--json`.
    pub fn token(&self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Unknown { .. } => "unknown",
            Self::Closed => "closed",
            Self::CloseDone => "close-done",
            Self::MarkFailed { .. } => "mark-failed",
            Self::Park { .. } => "park",
            Self::NeedsDecision { .. } => "needs-decision",
        }
    }
}

/// One row's reap decision, paired with the id so a caller can act on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reap {
    pub id: i64,
    /// Status observed while planning. Writers use this as a compare-and-set
    /// guard so a later human decision is never overwritten by a stale plan.
    pub observed_status: crate::issue::AgentDispatchStatus,
    pub verdict: ReapVerdict,
}

/// Secondary age threshold for a `spawning` reservation with no in-process
/// relaunch guard. The guard protects a slow open in the current daemon; after
/// a crash it is empty, and this threshold gives startup and scheduling delays
/// room before the reaper surfaces the row to a supervisor.
pub const SPAWNING_STALE_MS: i64 = 10 * 60 * 1000;

/// Whether a row last status-changed at `changed_at_ms` has sat in `spawning`
/// longer than `stale_ms` at `now_ms`. The caller supplies the clock; a
/// timestamp in the future (clock step) is never stale.
pub fn spawning_is_stale(changed_at_ms: i64, now_ms: i64, stale_ms: i64) -> bool {
    now_ms.saturating_sub(changed_at_ms) > stale_ms
}

/// Whether a row with this stage and artifact path is a plain run
/// (`agent run --track`, `session open --track`): it belongs to no pipeline
/// stage and promised no artifact, so there is no handoff to verify. A
/// stageless row that does name an artifact still owes that handoff.
pub fn is_plain_run(stage: Option<&str>, artifact_path: Option<&str>) -> bool {
    let blank = |v: Option<&str>| v.is_none_or(|s| s.trim().is_empty());
    blank(stage) && blank(artifact_path)
}

/// Classify one row.
///
/// Order matters: a terminal row is never reaped, a live or unknown worker is
/// never touched, and only a positively exited worker reaches artifact
/// classification. For a row that owes a handoff, [`ReapVerdict::CloseDone`]
/// additionally requires that the HEAD/artifact snapshot stayed stable; a
/// [plain run](is_plain_run) is decided by its exit code alone.
/// `artifact_exists` without `artifact_tracked` counts as *no handoff* only when the artifact-specific Git probes gave a definitive
/// negative and the HEAD/artifact snapshot stayed stable. An uncommitted file
/// is exactly the state a worker leaves behind when it dies mid-stage, and it
/// is also what a worker leaves when its sandbox forbade the commit (THE-91),
/// so it must never read as success.
pub fn classify(row: &AgentDispatch, facts: &ReapFacts) -> ReapVerdict {
    // A plain tracked run has no artifact/report handoff to reconcile. It can
    // be parked in `waiting_human` when its session is interrupted; once the
    // caller positively establishes that session is gone, release the issue
    // slot by failing the row. Pipeline rows keep their human decision point.
    if row.status == crate::issue::AgentDispatchStatus::WaitingHuman && row.stage.is_none() {
        return match facts.worker {
            WorkerLiveness::Live => ReapVerdict::Live,
            WorkerLiveness::Unknown => ReapVerdict::Unknown {
                why: "plain worker liveness could not be established; retry when the daemon is reachable, or reconcile this row by hand",
            },
            WorkerLiveness::Exited => ReapVerdict::MarkFailed {
                why: "plain worker session is gone; the interrupted run did not record a terminal result",
            },
        };
    }
    if !matches!(
        row.status,
        crate::issue::AgentDispatchStatus::Spawning | crate::issue::AgentDispatchStatus::Running
    ) {
        return ReapVerdict::Closed;
    }
    match facts.worker {
        WorkerLiveness::Live => return ReapVerdict::Live,
        WorkerLiveness::Unknown => {
            return ReapVerdict::Unknown {
                why: "worker liveness could not be established and there is no durable exit stamp; \
                     retry when the daemon is reachable, or reconcile this row by hand",
            };
        }
        WorkerLiveness::Exited => {}
    }
    // THE-4638: a running plain run has no artifact to look for, so its exit
    // code decides it, on the same line `agent run --track --wait` draws. A
    // spawning row is excluded: its stamp belongs to an earlier run.
    if row.status == crate::issue::AgentDispatchStatus::Running
        && is_plain_run(row.stage.as_deref(), row.artifact_path.as_deref())
    {
        return match row.exit_code {
            Some(0) => ReapVerdict::CloseDone,
            Some(_) => ReapVerdict::MarkFailed {
                why: "plain worker exited with a non-zero code",
            },
            None => ReapVerdict::Park {
                why: "plain worker is gone and its exit code was never observed (the daemon hosting it may have restarted)",
            },
        };
    }
    match (
        facts.artifact_tracked,
        facts.report_present && facts.report_gate_valid,
        facts.report_verdict,
    ) {
        (true, true, crate::pipeline_report::Verdict::Pass) if facts.worktree_unknown => {
            ReapVerdict::Unknown {
                why: "worker is gone but its worktree status could not be observed (git status failed); retry the reap, or reconcile this row by hand",
            }
        }
        // A positive result is only as good as the snapshot it came from: if
        // HEAD, the artifact bytes or the status moved while facts were
        // gathered, `artifact_tracked` and the gate check may describe
        // different commits, so never recommend an unattended close.
        (true, true, crate::pipeline_report::Verdict::Pass) if facts.artifact_snapshot_moved => {
            ReapVerdict::Unknown {
                why: "worker is gone but its worktree snapshot changed while it was observed; retry the reap, or reconcile this row by hand",
            }
        }
        (true, true, crate::pipeline_report::Verdict::Pass) if !facts.artifact_ok => {
            ReapVerdict::NeedsDecision {
                why: "worker is gone and its committed artifact is not this row's non-empty canonical handoff — Lead must review the row and decide whether to close it",
            }
        }
        (true, true, crate::pipeline_report::Verdict::Pass) if !facts.trusted_gate_ok => {
            ReapVerdict::NeedsDecision {
                why: "worker is gone and its report claims PASS, but no trusted gate attestation covers its HEAD — run `thegn dispatch gate <row>`, then `thegn dispatch set-status <row> done`",
            }
        }
        (true, true, crate::pipeline_report::Verdict::Pass) => ReapVerdict::CloseDone,
        (true, _, verdict)
            if facts.report_present && verdict != crate::pipeline_report::Verdict::Pass =>
        {
            ReapVerdict::NeedsDecision {
                why: match verdict {
                    crate::pipeline_report::Verdict::Fail => {
                        "worker is gone and its artifact IS committed, but its report verdict is FAIL — Lead must review the artifact and decide whether to close it"
                    }
                    crate::pipeline_report::Verdict::Blocked => {
                        "worker is gone and its artifact IS committed, but its report verdict is BLOCKED — Lead must review the artifact and decide whether to close it"
                    }
                    crate::pipeline_report::Verdict::Revise => {
                        "worker is gone and its artifact IS committed, but its report verdict is REVISE — Lead must review the artifact and decide whether to close it"
                    }
                    crate::pipeline_report::Verdict::None => {
                        "worker is gone and its artifact IS committed, but its report has no recognized verdict — Lead must review the artifact and decide whether to close it"
                    }
                    crate::pipeline_report::Verdict::Pass => unreachable!(),
                },
            }
        }
        (true, _, _) => ReapVerdict::NeedsDecision {
            why: "worker is gone and its artifact IS committed, but its report is missing or \
                  claims PASS without a successful gate citation — read the artifact and close \
                  it yourself; auto-closing would mean forcing the gate or inventing evidence",
        },
        // A negative artifact result is actionable only when both the
        // artifact-specific probes and the enclosing worktree snapshot were
        // observed. Otherwise a concurrent commit or failed Git read could
        // turn stale absence into an unattended failure.
        (false, _, _) if facts.artifact_probe_unknown || facts.artifact_snapshot_moved => {
            ReapVerdict::Unknown {
                why: "worker is gone but whether its artifact is committed could not be observed (an artifact Git probe failed or the worktree snapshot changed); retry the reap, or reconcile this row by hand",
            }
        }
        (false, _, _) if facts.artifact_exists => ReapVerdict::MarkFailed {
            why: "worker is gone and its artifact exists but is NOT committed and clean in \
                  HEAD — an uncommitted or subsequently edited artifact is not a handoff (a \
                  worker whose sandbox forbade the commit leaves exactly this state; see THE-91)",
        },
        (false, _, _) => ReapVerdict::MarkFailed {
            why: "worker is gone and its artifact was never written — the stage produced \
                  nothing",
        },
    }
}

/// Classify a whole roster against the live session set.
///
/// `facts_for` supplies the per-row filesystem/git facts; the caller gathers
/// them because only the host can stat a worktree. Rows are returned in input
/// order so a caller can zip them back.
pub fn plan<F>(rows: &[AgentDispatch], mut facts_for: F) -> Vec<Reap>
where
    F: FnMut(&AgentDispatch) -> ReapFacts,
{
    rows.iter()
        .map(|r| Reap {
            id: r.id,
            observed_status: r.status,
            verdict: classify(r, &facts_for(r)),
        })
        .collect()
}

/// Count each verdict kind — the one-line summary a supervisor reads first.
pub fn summarize(reaps: &[Reap]) -> ReapSummary {
    let mut s = ReapSummary::default();
    for r in reaps {
        match r.verdict {
            ReapVerdict::Live => s.live += 1,
            ReapVerdict::Unknown { .. } => s.unknown += 1,
            ReapVerdict::Closed => s.closed += 1,
            ReapVerdict::CloseDone => s.close_done += 1,
            ReapVerdict::MarkFailed { .. } => s.mark_failed += 1,
            ReapVerdict::Park { .. } => s.park += 1,
            ReapVerdict::NeedsDecision { .. } => s.needs_decision += 1,
        }
    }
    s
}

/// Verdict tallies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReapSummary {
    pub live: usize,
    pub unknown: usize,
    pub closed: usize,
    pub close_done: usize,
    pub mark_failed: usize,
    pub park: usize,
    pub needs_decision: usize,
}

impl ReapSummary {
    /// Rows a reap would change.
    pub fn actionable(&self) -> usize {
        self.close_done + self.mark_failed + self.park
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::AgentDispatchStatus as S;

    #[test]
    fn spawning_staleness_is_a_pure_threshold() {
        let now = 10_000_000;
        assert!(!spawning_is_stale(now, now, SPAWNING_STALE_MS));
        assert!(!spawning_is_stale(
            now - SPAWNING_STALE_MS,
            now,
            SPAWNING_STALE_MS
        ));
        assert!(spawning_is_stale(
            now - SPAWNING_STALE_MS - 1,
            now,
            SPAWNING_STALE_MS
        ));
        assert!(
            !spawning_is_stale(now + 1, now, SPAWNING_STALE_MS),
            "future stamp"
        );
    }

    #[test]
    fn a_foreign_epoch_is_an_exit_only_when_its_daemon_and_session_are_gone() {
        let others = std::collections::HashSet::from(["sibling".to_string()]);
        for (epoch, session_live, want) in [
            (Some("old"), false, EpochVerdict::Orphaned),
            (Some("old"), true, EpochVerdict::Keep),
            (Some("sibling"), false, EpochVerdict::Keep),
            (Some("own"), false, EpochVerdict::Keep),
            (Some("own"), true, EpochVerdict::Keep),
            (None, false, EpochVerdict::Keep),
            (None, true, EpochVerdict::Claim),
        ] {
            assert_eq!(
                classify_epoch(epoch, "own", &others, session_live),
                want,
                "{epoch:?} live={session_live}"
            );
        }
    }

    fn row(id: i64, status: S) -> AgentDispatch {
        AgentDispatch {
            id,
            issue_id: "linear:THE-1".into(),
            worktree_path: "/wt/a".into(),
            agent_name: "coder".into(),
            dispatched_at_ms: id,
            status,
            stage: Some("code".into()),
            parent_id: None,
            session_id: Some(format!("s{id}")),
            artifact_path: Some("a.md".into()),
            note: None,
            chunk_path: None,
            report: None,
            exit_code: None,
            exited_at_ms: None,
        }
    }

    const GONE_COMMITTED_REPORTED: ReapFacts = ReapFacts {
        worker: WorkerLiveness::Exited,
        artifact_exists: true,
        artifact_tracked: true,
        artifact_probe_unknown: false,
        artifact_snapshot_moved: false,
        artifact_ok: true,
        report_present: true,
        report_verdict: crate::pipeline_report::Verdict::Pass,
        report_gate_valid: true,
        worktree_unknown: false,
        trusted_gate_ok: true,
    };

    #[test]
    fn a_live_worker_is_never_reaped() {
        let f = ReapFacts {
            worker: WorkerLiveness::Live,
            ..GONE_COMMITTED_REPORTED
        };
        assert_eq!(classify(&row(1, S::Running), &f), ReapVerdict::Live);
        assert!(!classify(&row(1, S::Running), &f).is_actionable());
    }

    #[test]
    fn a_terminal_row_is_never_reaped_however_dead_its_worker() {
        for st in [S::Done, S::Failed, S::Abandoned, S::Merged] {
            assert_eq!(
                classify(&row(1, st), &GONE_COMMITTED_REPORTED),
                ReapVerdict::Closed,
                "{st:?}"
            );
        }
    }

    #[test]
    fn queued_and_parked_rows_do_not_require_a_live_worker() {
        for st in [S::Queued, S::WaitingHuman, S::PrOpen] {
            assert_eq!(
                classify(&row(1, st), &GONE_COMMITTED_REPORTED),
                ReapVerdict::Closed,
                "{st:?}"
            );
        }
    }

    #[test]
    fn exited_plain_waiting_human_row_is_failed_but_live_or_unknown_is_preserved() {
        let mut plain = row(1, S::WaitingHuman);
        plain.stage = None;
        assert!(matches!(
            classify(&plain, &GONE_COMMITTED_REPORTED),
            ReapVerdict::MarkFailed { why } if why.contains("plain worker session is gone")
        ));
        assert_eq!(
            classify(
                &plain,
                &ReapFacts {
                    worker: WorkerLiveness::Live,
                    ..GONE_COMMITTED_REPORTED
                }
            ),
            ReapVerdict::Live
        );
        assert!(matches!(
            classify(
                &plain,
                &ReapFacts {
                    worker: WorkerLiveness::Unknown,
                    ..GONE_COMMITTED_REPORTED
                }
            ),
            ReapVerdict::Unknown { .. }
        ));
    }

    /// Nothing observed in git: what the host supplies for a plain run.
    const GONE_NO_ARTIFACT: ReapFacts = ReapFacts {
        artifact_exists: false,
        artifact_tracked: false,
        artifact_ok: false,
        report_present: false,
        report_verdict: crate::pipeline_report::Verdict::None,
        report_gate_valid: false,
        trusted_gate_ok: false,
        ..GONE_COMMITTED_REPORTED
    };

    #[test]
    fn exited_plain_running_row_is_decided_by_its_exit_code() {
        for (exit_code, token, reason) in [
            (Some(0), "close-done", ""),
            (Some(1), "mark-failed", "non-zero"),
            (None, "park", "restarted"),
        ] {
            let mut plain = row(1, S::Running);
            plain.stage = None;
            plain.artifact_path = None;
            plain.exit_code = exit_code;
            plain.exited_at_ms = Some(2);
            let verdict = classify(&plain, &GONE_NO_ARTIFACT);
            assert_eq!(verdict.token(), token, "{exit_code:?}");
            assert!(verdict.is_actionable(), "{exit_code:?}");
            if let ReapVerdict::MarkFailed { why } | ReapVerdict::Park { why } = verdict {
                assert!(why.contains(reason), "{exit_code:?}: {why}");
                assert!(!why.contains("artifact"), "{exit_code:?}: {why}");
            }
            // The exit code never outranks a live or unknown worker.
            for (worker, token) in [
                (WorkerLiveness::Live, "live"),
                (WorkerLiveness::Unknown, "unknown"),
            ] {
                let facts = ReapFacts {
                    worker,
                    ..GONE_NO_ARTIFACT
                };
                assert_eq!(classify(&plain, &facts).token(), token, "{exit_code:?}");
            }
        }
    }

    #[test]
    fn a_clean_exit_does_not_close_a_row_that_owes_a_handoff() {
        let mut staged = row(1, S::Running);
        staged.exit_code = Some(0);
        let mut stageless_with_artifact = staged.clone();
        stageless_with_artifact.stage = None;
        let mut spawning = staged.clone();
        spawning.stage = None;
        spawning.artifact_path = None;
        spawning.status = S::Spawning;
        for row in [staged, stageless_with_artifact, spawning] {
            let verdict = classify(&row, &GONE_NO_ARTIFACT);
            assert_eq!(verdict.token(), "mark-failed", "{row:?}");
        }
    }

    #[test]
    fn committed_noncanonical_or_empty_artifact_needs_a_decision() {
        let facts = ReapFacts {
            artifact_ok: false,
            ..GONE_COMMITTED_REPORTED
        };
        assert!(matches!(
            classify(&row(1, S::Running), &facts),
            ReapVerdict::NeedsDecision { why } if why.contains("canonical")
        ));
    }

    #[test]
    fn gone_with_a_committed_artifact_and_a_report_closes_clean() {
        // The only case that may auto-close: report and trusted gate pass unforced.
        assert_eq!(
            classify(&row(1, S::Running), &GONE_COMMITTED_REPORTED),
            ReapVerdict::CloseDone
        );
    }

    #[test]
    fn pass_without_trusted_gate_needs_decision() {
        let facts = ReapFacts {
            trusted_gate_ok: false,
            ..GONE_COMMITTED_REPORTED
        };
        let verdict = classify(&row(1, S::Running), &facts);
        assert!(matches!(
            verdict,
            ReapVerdict::NeedsDecision { why } if why.contains("dispatch gate")
        ));
    }

    #[test]
    fn an_exited_worker_with_unknown_worktree_status_is_never_closed_done() {
        let facts = ReapFacts {
            worktree_unknown: true,
            trusted_gate_ok: true,
            artifact_ok: true,
            ..GONE_COMMITTED_REPORTED
        };
        let verdict = classify(&row(1, S::Running), &facts);
        assert_eq!(
            classify(&row(1, S::Running), &GONE_COMMITTED_REPORTED),
            ReapVerdict::CloseDone
        );
        assert!(
            matches!(&verdict, ReapVerdict::Unknown { .. }),
            "{verdict:?}"
        );
        assert!(!verdict.is_actionable());
        let ReapVerdict::Unknown { why } = verdict else {
            unreachable!("asserted unknown verdict above");
        };
        assert!(why.contains("retry the reap"), "{why}");
        assert!(why.contains("reconcile"), "{why}");
    }

    #[test]
    fn a_moved_snapshot_never_recommends_close_done() {
        // Regression: only negative artifact results consulted
        // `artifact_snapshot_moved`, so a complete-looking handoff observed
        // across a HEAD move still classified as CloseDone.
        let facts = ReapFacts {
            artifact_snapshot_moved: true,
            ..GONE_COMMITTED_REPORTED
        };
        let verdict = classify(&row(1, S::Running), &facts);
        assert!(
            matches!(&verdict, ReapVerdict::Unknown { why } if why.contains("retry the reap")),
            "{verdict:?}"
        );
        assert!(!verdict.is_actionable());
    }

    #[test]
    fn unknown_worktree_status_preserves_a_missing_artifact_for_retry() {
        let facts = ReapFacts {
            worker: WorkerLiveness::Exited,
            artifact_exists: false,
            artifact_tracked: false,
            artifact_probe_unknown: false,
            artifact_snapshot_moved: true,
            report_present: false,
            report_verdict: crate::pipeline_report::Verdict::None,
            report_gate_valid: false,
            worktree_unknown: true,
            trusted_gate_ok: true,
            artifact_ok: true,
        };
        assert!(matches!(
            classify(&row(1, S::Running), &facts),
            ReapVerdict::Unknown { why } if why.contains("retry the reap")
        ));
    }

    #[test]
    fn unknown_artifact_probe_does_not_mark_an_existing_artifact_failed() {
        let facts = ReapFacts {
            worker: WorkerLiveness::Exited,
            artifact_exists: true,
            artifact_tracked: false,
            artifact_probe_unknown: true,
            artifact_snapshot_moved: false,
            report_present: true,
            report_verdict: crate::pipeline_report::Verdict::Pass,
            report_gate_valid: true,
            worktree_unknown: true,
            trusted_gate_ok: false,
            artifact_ok: true,
        };
        let verdict = classify(&row(1, S::Running), &facts);
        assert!(
            matches!(&verdict, ReapVerdict::Unknown { why } if why.contains("retry the reap")),
            "{verdict:?}"
        );
        assert!(!verdict.is_actionable());
        // A confirmed modified artifact is a failure even if full status
        // output was unavailable; the artifact-specific diff exit 1 is
        // definitive and the HEAD/artifact snapshot stayed stable.
        let observed = ReapFacts {
            worktree_unknown: false,
            artifact_probe_unknown: false,
            ..facts
        };
        assert!(matches!(
            classify(&row(1, S::Running), &observed),
            ReapVerdict::MarkFailed { why } if why.contains("THE-91")
        ));
    }

    #[test]
    fn a_confirmed_artifact_negative_survives_unknown_full_status() {
        let facts = ReapFacts {
            worker: WorkerLiveness::Exited,
            artifact_exists: true,
            artifact_tracked: false,
            artifact_probe_unknown: false,
            artifact_snapshot_moved: false,
            report_present: false,
            report_verdict: crate::pipeline_report::Verdict::None,
            report_gate_valid: true,
            worktree_unknown: true,
            trusted_gate_ok: false,
            artifact_ok: true,
        };
        assert!(matches!(
            classify(&row(1, S::Running), &facts),
            ReapVerdict::MarkFailed { why } if why.contains("NOT committed")
        ));
    }

    #[test]
    fn artifact_probe_failure_keeps_an_exited_row_active_for_retry() {
        let facts = ReapFacts {
            worker: WorkerLiveness::Exited,
            artifact_exists: true,
            artifact_tracked: false,
            artifact_probe_unknown: true,
            artifact_snapshot_moved: false,
            report_present: false,
            report_verdict: crate::pipeline_report::Verdict::None,
            report_gate_valid: true,
            worktree_unknown: false,
            trusted_gate_ok: false,
            artifact_ok: true,
        };
        assert!(matches!(
            classify(&row(1, S::Running), &facts),
            ReapVerdict::Unknown { why } if why.contains("retry the reap")
        ));
    }

    #[test]
    fn committed_artifacts_with_non_pass_verdicts_need_a_lead_decision() {
        for (verdict, label) in [
            (crate::pipeline_report::Verdict::Fail, "FAIL"),
            (crate::pipeline_report::Verdict::Blocked, "BLOCKED"),
            (crate::pipeline_report::Verdict::Revise, "REVISE"),
            (crate::pipeline_report::Verdict::None, "verdict"),
        ] {
            let facts = ReapFacts {
                report_verdict: verdict,
                ..GONE_COMMITTED_REPORTED
            };
            let ReapVerdict::NeedsDecision { why } = classify(&row(1, S::Running), &facts) else {
                panic!("{verdict} must not close done");
            };
            assert!(why.contains(label), "{why}");
            assert!(why.contains("Lead"), "{why}");
        }
    }

    #[test]
    fn gone_with_a_committed_artifact_but_no_report_needs_a_human() {
        // The 2026-08-29 shape, and the one the supervisor hand-resolved ~15
        // times: real work in git, contract incomplete. Auto-closing means
        // forcing the gate or inventing a report — neither is the tool's call.
        let f = ReapFacts {
            report_present: false,
            report_verdict: crate::pipeline_report::Verdict::None,
            report_gate_valid: true,
            worktree_unknown: false,
            trusted_gate_ok: true,
            artifact_ok: true,
            ..GONE_COMMITTED_REPORTED
        };
        let v = classify(&row(1, S::Running), &f);
        assert!(matches!(v, ReapVerdict::NeedsDecision { .. }), "{v:?}");
        assert!(!v.is_actionable(), "a human decides this one");
        assert_eq!(v.token(), "needs-decision");
    }

    #[test]
    fn an_uncommitted_artifact_is_not_a_handoff() {
        // THE-91: a worker whose sandbox forbade `git commit` leaves the file
        // on disk and untracked. That must read as failure, never success.
        let f = ReapFacts {
            worker: WorkerLiveness::Exited,
            artifact_exists: true,
            artifact_tracked: false,
            artifact_probe_unknown: false,
            artifact_snapshot_moved: false,
            report_present: false,
            report_verdict: crate::pipeline_report::Verdict::None,
            report_gate_valid: true,
            worktree_unknown: false,
            trusted_gate_ok: true,
            artifact_ok: true,
        };
        match classify(&row(1, S::Running), &f) {
            ReapVerdict::MarkFailed { why } => {
                assert!(
                    why.contains("not committed") || why.contains("NOT committed"),
                    "{why}"
                );
                assert!(why.contains("THE-91"), "{why}");
            }
            other => panic!("expected MarkFailed, got {other:?}"),
        }
    }

    #[test]
    fn gone_with_no_artifact_at_all_is_a_plain_failure() {
        let f = ReapFacts {
            worker: WorkerLiveness::Exited,
            artifact_exists: false,
            artifact_tracked: false,
            artifact_probe_unknown: false,
            artifact_snapshot_moved: false,
            report_present: false,
            report_verdict: crate::pipeline_report::Verdict::None,
            report_gate_valid: true,
            worktree_unknown: false,
            trusted_gate_ok: true,
            artifact_ok: true,
        };
        match classify(&row(1, S::Running), &f) {
            ReapVerdict::MarkFailed { why } => assert!(why.contains("never written"), "{why}"),
            other => panic!("expected MarkFailed, got {other:?}"),
        }
    }

    #[test]
    fn a_report_without_a_committed_artifact_still_fails() {
        // A worker that reported success but never committed has not handed
        // anything off; the report alone must not rescue it.
        let f = ReapFacts {
            worker: WorkerLiveness::Exited,
            artifact_exists: true,
            artifact_tracked: false,
            artifact_probe_unknown: false,
            artifact_snapshot_moved: false,
            report_present: true,
            report_verdict: crate::pipeline_report::Verdict::Pass,
            report_gate_valid: true,
            worktree_unknown: false,
            trusted_gate_ok: true,
            artifact_ok: true,
        };
        assert!(matches!(
            classify(&row(1, S::Running), &f),
            ReapVerdict::MarkFailed { .. }
        ));
    }

    #[test]
    fn plan_and_summary_describe_a_whole_roster() {
        let rows = vec![
            row(1, S::Running), // live
            row(2, S::Running), // close-done
            row(3, S::Running), // needs-decision
            row(4, S::Running), // mark-failed
            row(5, S::Done),    // closed
        ];
        let out = plan(&rows, |r| match r.id {
            1 => ReapFacts {
                worker: WorkerLiveness::Live,
                ..GONE_COMMITTED_REPORTED
            },
            2 => GONE_COMMITTED_REPORTED,
            3 => ReapFacts {
                report_present: false,
                report_verdict: crate::pipeline_report::Verdict::None,
                report_gate_valid: true,
                worktree_unknown: false,
                trusted_gate_ok: true,
                artifact_ok: true,
                ..GONE_COMMITTED_REPORTED
            },
            _ => ReapFacts {
                worker: WorkerLiveness::Exited,
                artifact_exists: false,
                artifact_tracked: false,
                artifact_probe_unknown: false,
                artifact_snapshot_moved: false,
                report_present: false,
                report_verdict: crate::pipeline_report::Verdict::None,
                report_gate_valid: true,
                worktree_unknown: false,
                trusted_gate_ok: true,
                artifact_ok: true,
            },
        });
        assert_eq!(out.len(), 5);
        assert_eq!(out[0].id, 1);
        let s = summarize(&out);
        assert_eq!(s.live, 1);
        assert_eq!(s.unknown, 0);
        assert_eq!(s.close_done, 1);
        assert_eq!(s.needs_decision, 1);
        assert_eq!(s.mark_failed, 1);
        assert_eq!(s.closed, 1);
        assert_eq!(
            s.actionable(),
            2,
            "only close-done and mark-failed change rows"
        );
    }

    #[test]
    fn unknown_liveness_never_reaps_even_a_complete_handoff() {
        for status in [S::Spawning, S::Running] {
            let facts = ReapFacts {
                worker: WorkerLiveness::Unknown,
                ..GONE_COMMITTED_REPORTED
            };
            let verdict = classify(&row(1, status), &facts);
            let ReapVerdict::Unknown { why } = &verdict else {
                panic!("unknown worker must remain unreaped, got {verdict:?}");
            };
            assert!(!verdict.is_actionable());
            assert!(why.contains("retry"), "{why}");
            assert!(why.contains("reconcile"), "{why}");
            assert_eq!(verdict.token(), "unknown");
        }
    }

    #[test]
    fn unknown_liveness_is_counted_and_never_actionable() {
        let reaps = plan(&[row(1, S::Running)], |_| ReapFacts {
            worker: WorkerLiveness::Unknown,
            ..GONE_COMMITTED_REPORTED
        });
        let summary = summarize(&reaps);
        assert_eq!(summary.unknown, 1);
        assert_eq!(summary.actionable(), 0);
    }
}
