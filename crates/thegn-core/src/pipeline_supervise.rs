//! The supervisor's policy — deciding what, if anything, thegn may do about
//! one pipeline lane without anybody watching.
//!
//! # The shape of the problem
//!
//! A `[[pipeline.stages]]` chart has no engine. Every transition, every
//! compile/test/lint run and every land is dispatched by hand by a supervising
//! agent, so the pipeline stalls the moment no agent session is open — and what
//! stalls with it is mostly **not judgement**. Running a build is a rule.
//! Classifying its output is a rule. Advancing a lane whose declared
//! preconditions are all met is a rule. Only deciding whether the work is any
//! good is judgement.
//!
//! This module is the rules, written down as a pure function. It is shaped
//! deliberately like [`crate::pipeline_reap`]: facts in, verdicts out, no
//! clock beyond the one the caller passes, nothing applied. The caller — the
//! daemon task or the `supervise run` verb — is the only thing that acts, and
//! `supervise plan` prints this function's output verbatim, which is what makes
//! the supervisor's behaviour reviewable before it is trusted.
//!
//! # The line it must not cross
//!
//! thegn deliberately rejected a native drain driver ("every driver feature
//! hard-codes judgement the prompt should own"). The daemon's reaper then
//! carved the exception this module generalizes: a transition may be applied
//! when *"applying it is arithmetic on recorded facts, not a judgement about
//! whether the work was any good"*.
//!
//! So every [`SuperviseAction::Advance`] and [`SuperviseAction::Enqueue`]
//! carries the exact [`Requirement`]s that were checked and met. The judgement
//! is the operator's, expressed once in each stage's `requires` list; this
//! function only checks it off. In particular there is **no action that creates
//! an approval** — granting is an operator-scoped write on a surface the daemon
//! does not hold — and there is no action that writes a quality verdict on a
//! row.
//!
//! A stage that declares **no** requirements therefore yields an advance
//! authorized by an empty list, and that is not a hole: it is the operator
//! having said, in the config file, that this transition needs no gate. It is
//! nonetheless the most consequential thing a chart can say, so it must never
//! render as a blank — [`Authorization::is_ungated`] exists so every surface
//! spells it out rather than printing an empty set.
//!
//! # Idempotence
//!
//! [`plan`] is a pure function of the facts, so calling it twice over unchanged
//! facts yields the same actions. It is the *facts* that make it converge:
//! a validation already recorded at the lane's current tip is not re-run, and a
//! transition whose child row already exists is not re-dispatched. Both are
//! keyed on the lane's **head commit**, never on a row's status — an earlier
//! prototype keyed on `(row, status)` and re-ran a 9-minute validation because
//! the row moved from `running` to `done` between passes.

use crate::config_pipeline::{Pipeline, Requirement, Supervisor};
use crate::issue::AgentDispatchStatus;
use crate::pipeline_approval::{Approval, lane_state_for};
use crate::pipeline_validate::ValidationClass;

/// How many times a validation may be re-run for the same tip before the
/// supervisor stops trying and asks for a person.
///
/// Only classes that are statements about the *run* rather than the tree are
/// retried at all ([`ValidationClass::is_retryable`]), so this bounds exactly
/// the case worth bounding: a transient environment failure. Two is the whole
/// budget because each attempt is a full compile, and because an environment
/// failure that survives one retry is not transient.
pub const MAX_VALIDATION_ATTEMPTS: u32 = 2;

/// One recorded validation run for a lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationRecord {
    /// The `[[tasks]]` entry that produced it.
    pub task: String,
    /// What it established.
    pub class: ValidationClass,
    /// The lane tip it was run against. A record for a different commit says
    /// nothing about the tree as it stands now.
    pub commit_sha: String,
    /// How many times this task has been run against this commit.
    pub attempts: u32,
}

/// Everything the supervisor has established about one roster row and its lane.
///
/// The caller gathers these — from the roster, from git, from the validation
/// and approval tables — so that this module can stay pure and exhaustively
/// testable. Each field is a *recorded fact*; none is an opinion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneFacts {
    /// The roster row id.
    pub row: i64,
    /// Tracker issue id (`"<provider>:<key>"`) — the lane's identity.
    pub issue_id: String,
    /// The `[[pipeline.stages]]` name this row is.
    pub stage: String,
    /// The row's recorded status.
    pub status: AgentDispatchStatus,
    /// Whether a worker may still be running here.
    ///
    /// **Unknown must map to `true`.** A row from before the exit columns
    /// existed, or one whose daemon died before it could stamp, has no exit
    /// record — and treating "no evidence it finished" as "it finished" is how
    /// a supervisor validates, and then advances past, work that is still being
    /// written. The roster spec states the same rule for slot accounting.
    pub worker_live: bool,
    /// The lane branch's current tip. Every staleness question — is this
    /// validation current, does this approval still apply — is answered against
    /// this.
    pub head_sha: String,
    /// The lane is already an ancestor of the target branch: it landed. Nothing
    /// further is owed, and re-examining it produces noise — a prototype filed
    /// four already-landed lanes as findings needing review, because a merged
    /// lane shows no diff and therefore looked like an empty change.
    pub merged_into_target: bool,
    /// The lane's ancestry against the target could not be established
    /// (checkout discovery, target resolution or the comparison failed), so
    /// `merged_into_target == false` proves nothing. The planner holds rather
    /// than acting on an unresolved tree.
    pub merge_ancestry_unknown: bool,
    /// The lane is already on the merge queue awaiting a fold.
    pub enqueued: bool,
    /// The row's handoff artifact is committed in `HEAD` and unchanged there.
    pub artifact_tracked: bool,
    /// Verification of the handoff could not settle on one snapshot (HEAD, the
    /// artifact or git status moved or was unreadable): `artifact_tracked` is
    /// not trustworthy and the ParentArtifact requirement is unmet.
    pub worktree_unknown: bool,
    /// The row carries a worker report.
    pub report_present: bool,
    /// Validation runs recorded for this row, at any commit.
    pub validations: Vec<ValidationRecord>,
    /// The approval recorded for this lane and stage, if any.
    pub approval: Option<Approval>,
    /// Stage names already dispatched with this row as their parent. A stage
    /// present here has been advanced into and must not be dispatched twice.
    pub child_stages: Vec<String>,
}

/// Why a lane needs a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EscalationReason {
    /// A validation established a verdict about the code.
    ValidationFailed {
        /// The `[[tasks]]` entry that failed.
        task: String,
        /// What it established.
        class: ValidationClass,
    },
    /// A validation could not establish anything, and the retry budget is
    /// spent. Deliberately distinct from [`Self::ValidationFailed`]: this is a
    /// statement about the machine, and reporting it as a verdict about the
    /// branch would send an agent to fix working code.
    ValidationUnresolved {
        /// The `[[tasks]]` entry that never produced a verdict.
        task: String,
        /// The last class seen.
        class: ValidationClass,
    },
    /// Everything mechanical is done and the lane is waiting on a human
    /// decision. **This is the doorbell** — the queue entry that says a session
    /// has something to rule on.
    AwaitingApproval {
        /// The stage whose output needs reading.
        stage: String,
        /// The exact commit to review. Approving anything else will not
        /// authorize the transition.
        commit_sha: String,
    },
    /// The handoff itself is incomplete: the worker produced no committed
    /// artifact, or filed no report. The work may be real but the contract was
    /// not completed, and closing it is a person's call.
    HandoffIncomplete {
        /// The requirement that is not met.
        missing: Requirement,
    },
    /// A requirement asks for a passing validation result, but nothing is
    /// permitted to produce one — `validate_on_exit` is off.
    ///
    /// Deliberately distinct from [`Self::HandoffIncomplete`]: the lane's
    /// handoff may be perfect, and reporting it as broken sends the reader
    /// looking for a fault in the work instead of at the configuration. This is
    /// the silent-park case, so it names the remedy.
    ValidationNotPermitted {
        /// The stage whose output cannot be validated.
        stage: String,
    },
    /// A passing validation is required, but the stage has no validation tasks
    /// to produce the required result.
    ValidationTasksMissing {
        /// The stage whose `validate` list is empty.
        stage: String,
    },
    /// The chart names a `next` stage that is not configured — config drifted
    /// under a running pipeline.
    StageMissing {
        /// The name that resolves to nothing.
        name: String,
    },
    /// A configured requirement gate names an entry this build does not know,
    /// so the transition cannot be checked — and the requested fact was never
    /// established.
    UnknownRequirement {
        /// Where the unreadable gate lives, e.g. `stage "review" requires` or
        /// `pipeline.supervisor.land_requires`.
        gate: String,
        /// The offending entry and the known vocabulary.
        detail: String,
    },
}

impl EscalationReason {
    /// A short token for tables, `--json` and de-duplication by the applier.
    pub fn token(&self) -> &'static str {
        match self {
            Self::ValidationFailed { .. } => "validation-failed",
            Self::ValidationUnresolved { .. } => "validation-unresolved",
            Self::AwaitingApproval { .. } => "awaiting-approval",
            Self::HandoffIncomplete { .. } => "handoff-incomplete",
            Self::ValidationNotPermitted { .. } => "validation-not-permitted",
            Self::ValidationTasksMissing { .. } => "validation-tasks-missing",
            Self::StageMissing { .. } => "stage-missing",
            Self::UnknownRequirement { .. } => "unknown-requirement",
        }
    }

    /// Whether this escalation is a request for **judgement** (as opposed to a
    /// report that something is broken). Only these should ring the doorbell
    /// for a reviewing session; the rest are findings to read when convenient.
    pub fn wants_primary(&self) -> bool {
        matches!(self, Self::AwaitingApproval { .. })
    }

    /// One operator-facing line.
    pub fn explain(&self) -> String {
        match self {
            Self::ValidationFailed { task, class } => {
                format!("{task} recorded {}", class.as_str())
            }
            Self::ValidationUnresolved { task, class } => format!(
                "{task} never produced a verdict after {MAX_VALIDATION_ATTEMPTS} attempts \
                 (last: {}) — this is a fact about the machine, not about the branch",
                class.as_str()
            ),
            Self::AwaitingApproval { stage, commit_sha } => {
                format!("stage {stage} is ready and awaits approval of {commit_sha}")
            }
            Self::HandoffIncomplete { missing } => format!(
                "the handoff is incomplete: {} is not satisfied",
                missing.as_str()
            ),
            Self::ValidationNotPermitted { stage } => format!(
                "stage {stage} requires a passing validation result, but \
                 [pipeline.supervisor] validate_on_exit is false so nothing will ever record \
                 one — set validate_on_exit = true, or drop the {:?} requirement",
                Requirement::ValidationGreen.as_str()
            ),
            Self::ValidationTasksMissing { stage } => format!(
                "stage {stage} requires {:?}, but its `validate` list has no entries; add a validation task or remove the requirement",
                Requirement::ValidationGreen.as_str()
            ),
            Self::StageMissing { name } => {
                format!("`next` names {name:?}, which is not a configured stage")
            }
            Self::UnknownRequirement { gate, detail } => {
                format!("configuration error: {gate}: {detail} — refusing the transition")
            }
        }
    }
}

/// The recorded facts that permitted a mutating action.
///
/// A newtype rather than a bare `Vec<Requirement>` for one reason: the empty
/// case is meaningful and dangerous to render as nothing. A stage that declares
/// no `requires` advances with no gate at all, which may be exactly what the
/// operator intended — and is the single most important thing for them to be
/// able to *see* in a plan. A bare vector invites `join(", ")`, which prints an
/// empty string and reads as a rendering bug rather than as an ungated
/// transition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Authorization(Vec<Requirement>);

impl Authorization {
    /// The requirements checked and met, in [`Requirement::ALL`] order.
    pub fn met(&self) -> &[Requirement] {
        &self.0
    }

    /// True when the target declared no requirements — the transition is
    /// ungated by the operator's own choice.
    pub fn is_ungated(&self) -> bool {
        self.0.is_empty()
    }

    /// One phrase for a plan line or a JSON detail. Never empty: an ungated
    /// transition says so in words.
    pub fn describe(&self) -> String {
        if self.is_ungated() {
            return "no requirements declared — this transition is ungated".to_string();
        }
        self.0
            .iter()
            .map(|r| r.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The met requirements as their stable config spellings, for `--json`.
    pub fn tokens(&self) -> Vec<&'static str> {
        self.0.iter().map(|r| r.as_str()).collect()
    }
}

impl From<Vec<Requirement>> for Authorization {
    fn from(v: Vec<Requirement>) -> Self {
        Authorization(v)
    }
}

/// What the supervisor should do about one lane. Exactly one per lane per pass,
/// so a plan reads as one line per lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuperviseAction {
    /// Run these `[[tasks]]` entries against the lane and record the results.
    /// Pure observation: writes no roster status and dispatches nothing.
    Validate {
        /// The roster row.
        row: i64,
        /// The `[[tasks]]` names still owed for the lane's current tip.
        tasks: Vec<String>,
        /// The tip they will be recorded against.
        commit_sha: String,
    },
    /// Dispatch the next stage.
    ///
    /// `authorized_by` is not decoration: the variant cannot be built without
    /// it, so an advance always carries the recorded facts that permitted it,
    /// and `supervise plan` can print *why* rather than merely *what*.
    Advance {
        /// The parent roster row.
        row: i64,
        /// The stage to dispatch.
        next_stage: String,
        /// The recorded facts that permitted this. Empty means the target
        /// stage declared no requirements — see [`Authorization::is_ungated`].
        authorized_by: Authorization,
    },
    /// Hand the lane to the merge queue. The supervisor never lands anything
    /// itself — the queue owns serialization and the fold gate.
    Enqueue {
        /// The terminal roster row.
        row: i64,
        /// The approved commit, carried so the applier can re-check it against
        /// the tip it actually enqueues rather than trusting this plan.
        commit_sha: String,
        /// The recorded facts that permitted this.
        authorized_by: Authorization,
    },
    /// This lane needs a person.
    Escalate {
        /// The roster row.
        row: i64,
        /// Why.
        why: EscalationReason,
    },
    /// Nothing to do, and here is why. Emitted for every lane the supervisor
    /// looked at and left alone, because a plan that silently omits a lane is
    /// indistinguishable from one that never saw it.
    Hold {
        /// The roster row.
        row: i64,
        /// Why nothing is owed.
        why: &'static str,
    },
}

impl SuperviseAction {
    /// The roster row this action concerns.
    pub fn row(&self) -> i64 {
        match self {
            Self::Validate { row, .. }
            | Self::Advance { row, .. }
            | Self::Enqueue { row, .. }
            | Self::Escalate { row, .. }
            | Self::Hold { row, .. } => *row,
        }
    }

    /// A short token for tables and `--json`.
    pub fn token(&self) -> &'static str {
        match self {
            Self::Validate { .. } => "validate",
            Self::Advance { .. } => "advance",
            Self::Enqueue { .. } => "enqueue",
            Self::Escalate { .. } => "escalate",
            Self::Hold { .. } => "hold",
        }
    }

    /// Does applying this action change anything outside the validation record?
    /// `Validate` and `Hold` are observation; the rest move work.
    pub fn is_mutating(&self) -> bool {
        matches!(self, Self::Advance { .. } | Self::Enqueue { .. })
    }
}

/// Decide what to do about every lane.
///
/// Returns exactly one action per input lane, in input order. `now_ms` is the
/// caller's clock (approval expiry is the only time-dependent rule).
///
/// **This function answers the counterfactual, and never consults
/// `[pipeline.supervisor] enabled`.** That is deliberate: `supervise plan`'s
/// whole job is to report what *would* happen on a chart the operator has not
/// switched on yet. Honouring `enabled` is therefore the APPLIER's
/// responsibility, and an applier that forgets it will act on a disabled
/// supervisor. The per-capability switches (`validate_on_exit`, `advance`,
/// `land`) are enforced here, because they change the plan itself.
pub fn plan(
    lanes: &[LaneFacts],
    pipeline: &Pipeline,
    sup: &Supervisor,
    now_ms: i64,
) -> Vec<SuperviseAction> {
    lanes
        .iter()
        .map(|lane| plan_one(lane, pipeline, sup, now_ms))
        .collect()
}

/// The per-lane decision. The order of the tests is the contract: each one
/// establishes a precondition the next depends on.
fn plan_one(
    lane: &LaneFacts,
    pipeline: &Pipeline,
    sup: &Supervisor,
    now_ms: i64,
) -> SuperviseAction {
    let row = lane.row;

    // 1. Landed work is finished work. Checked first because a merged lane
    //    shows no diff against the target and every later test would read it as
    //    an empty, suspicious change.
    if lane.merged_into_target {
        return hold(row, "already merged into the target branch");
    }

    // 1b. An unresolved ancestry check is not "not merged": holding keeps
    //     failed checkout/target/ancestry discovery from authorizing actions.
    if lane.merge_ancestry_unknown {
        return hold(
            row,
            "could not determine the lane's ancestry against the target branch",
        );
    }

    // 2. Never touch a lane whose worker may still be writing to it. An absent
    //    exit stamp counts as live (see `LaneFacts::worker_live`).
    if lane.worker_live {
        return hold(row, "a worker may still be running here");
    }

    // 3. Every question below — is this validation current, does this approval
    //    still apply, what exactly should be reviewed — is asked *about a
    //    tree*. Without a resolvable tip there is no tree: nothing to decide,
    //    and nothing a person could act on either.
    //
    //    Found by running the planner over a real roster. Rows from
    //    long-finished batches whose worktrees have since been removed resolve
    //    to an empty head, and without this guard every one of them asked a
    //    reviewer to "approve ''" — the same class of unactionable noise that
    //    made the shell prototype's queue unreadable.
    if lane.head_sha.trim().len() < crate::pipeline_approval::MIN_SHA_PREFIX {
        return hold(
            row,
            "the lane's head commit cannot be resolved (its worktree is gone or has no commits)",
        );
    }

    // 4. A row somebody parked or gave up on is theirs, not the supervisor's.
    match lane.status {
        AgentDispatchStatus::Failed
        | AgentDispatchStatus::Abandoned
        | AgentDispatchStatus::Merged
        | AgentDispatchStatus::Landed
        | AgentDispatchStatus::Superseded
        | AgentDispatchStatus::Keep => {
            return hold(row, "the row already reached a terminal state");
        }
        AgentDispatchStatus::Unknown => {
            return hold(row, "the row's stored status is not recognized");
        }
        AgentDispatchStatus::WaitingHuman => {
            // Deliberately NOT a hold: a parked row is often parked awaiting
            // exactly the validation the supervisor can supply, and recording
            // it is what lets the person unpark it. Advancing is still refused
            // below, because only a `done` row has finished its stage.
        }
        _ => {}
    }

    let Some(stage) = pipeline.stage(&lane.stage) else {
        // The row names a stage the chart no longer has. Nothing can be decided
        // about it mechanically.
        return hold(row, "the row's stage is not in the configured chart");
    };

    // 5. A recorded child at a different stage means this row handed the lane
    //    on. Keep using that durable handoff even if the chart's `next` changes
    //    while the child runs. Same-stage children can be chunks or retries and
    //    do not prove a handoff. Several rows of one lane share a worktree, so
    //    re-validating here could run tasks in the child's live tree.
    if lane
        .child_stages
        .iter()
        .any(|child_stage| child_stage != &lane.stage)
    {
        return hold(row, "a later stage has already been dispatched");
    }

    // 6. Validation: is anything still owed for the lane's CURRENT tip?
    if sup.validate_on_exit {
        match validation_state(lane, stage.validate_tasks().as_slice()) {
            ValidationState::Owed(tasks) => {
                return SuperviseAction::Validate {
                    row,
                    tasks,
                    commit_sha: lane.head_sha.clone(),
                };
            }
            ValidationState::Failed { task, class } => {
                return SuperviseAction::Escalate {
                    row,
                    why: EscalationReason::ValidationFailed { task, class },
                };
            }
            ValidationState::Unresolved { task, class } => {
                return SuperviseAction::Escalate {
                    row,
                    why: EscalationReason::ValidationUnresolved { task, class },
                };
            }
            ValidationState::AllGreen => {}
        }
    }

    // 7. Where does this lane go next?
    match stage.next_name() {
        Some(next_name) => {
            let Some(next) = pipeline.stage(next_name) else {
                return SuperviseAction::Escalate {
                    row,
                    why: EscalationReason::StageMissing {
                        name: next_name.to_string(),
                    },
                };
            };
            if lane.status != AgentDispatchStatus::Done {
                return hold(row, "the stage is not closed yet, so nothing follows it");
            }
            if !sup.advance {
                return hold(row, "advancing is switched off in [pipeline.supervisor]");
            }
            let required = match next.parsed_requires() {
                Ok(required) => required,
                Err(detail) => {
                    return SuperviseAction::Escalate {
                        row,
                        why: EscalationReason::UnknownRequirement {
                            gate: format!("stage {next_name:?} requires"),
                            detail,
                        },
                    };
                }
            };
            match check(
                lane,
                &required,
                stage.validate_tasks().as_slice(),
                sup,
                now_ms,
            ) {
                Ok(authorized_by) => SuperviseAction::Advance {
                    row,
                    next_stage: next_name.to_string(),
                    authorized_by: authorized_by.into(),
                },
                Err(why) => SuperviseAction::Escalate { row, why },
            }
        }
        None => {
            // Terminal stage: the lane's destination is the merge queue.
            if lane.enqueued {
                return hold(row, "the lane is already on the merge queue");
            }
            if lane.status != AgentDispatchStatus::Done {
                return hold(row, "the stage is not closed yet, so nothing follows it");
            }
            if !sup.land {
                return hold(row, "landing is switched off in [pipeline.supervisor]");
            }
            let required = match sup.parsed_land_requires() {
                Ok(required) => required,
                Err(detail) => {
                    return SuperviseAction::Escalate {
                        row,
                        why: EscalationReason::UnknownRequirement {
                            gate: "pipeline.supervisor.land_requires".to_string(),
                            detail,
                        },
                    };
                }
            };
            match check(
                lane,
                &required,
                stage.validate_tasks().as_slice(),
                sup,
                now_ms,
            ) {
                Ok(authorized_by) => SuperviseAction::Enqueue {
                    row,
                    commit_sha: lane.head_sha.clone(),
                    authorized_by: authorized_by.into(),
                },
                Err(why) => SuperviseAction::Escalate { row, why },
            }
        }
    }
}

fn hold(row: i64, why: &'static str) -> SuperviseAction {
    SuperviseAction::Hold { row, why }
}

/// Where a lane stands on the validation its stage declares.
enum ValidationState {
    /// These tasks have no current, usable result and should be run.
    Owed(Vec<String>),
    /// A task established a verdict about the code.
    Failed {
        task: String,
        class: ValidationClass,
    },
    /// A task never established anything and the retry budget is spent.
    Unresolved {
        task: String,
        class: ValidationClass,
    },
    /// Every declared task recorded green for the current tip (vacuously true
    /// for a stage that declares none).
    AllGreen,
}

/// Fold the lane's validation records against what its stage declares.
///
/// Only records at the lane's **current tip** count. A green result for an
/// earlier commit is a true statement about a tree that no longer exists, and
/// treating it as current is exactly how unvalidated code advances.
fn validation_state(lane: &LaneFacts, declared: &[&str]) -> ValidationState {
    let mut owed: Vec<String> = Vec::new();
    for task in declared {
        let current = lane
            .validations
            .iter()
            .find(|v| v.task == *task && commit_matches(&v.commit_sha, &lane.head_sha));
        match current {
            None => owed.push((*task).to_string()),
            Some(v) if v.class.is_green() => {}
            Some(v) if v.class.blames_code() => {
                return ValidationState::Failed {
                    task: v.task.clone(),
                    class: v.class,
                };
            }
            // Retryable: a statement about the run, not the tree. Try again
            // until the budget is spent, then ask a person — and say plainly
            // that it is the machine, not the branch.
            Some(v) if v.attempts < MAX_VALIDATION_ATTEMPTS => owed.push(v.task.clone()),
            Some(v) => {
                return ValidationState::Unresolved {
                    task: v.task.clone(),
                    class: v.class,
                };
            }
        }
    }
    if owed.is_empty() {
        ValidationState::AllGreen
    } else {
        ValidationState::Owed(owed)
    }
}

/// Check every requirement against the lane, returning the met set or the first
/// unmet one. Requirements are checked in [`Requirement::ALL`] order so the
/// reported failure is stable rather than dependent on config ordering.
fn check(
    lane: &LaneFacts,
    required: &[Requirement],
    declared: &[&str],
    sup: &Supervisor,
    now_ms: i64,
) -> Result<Vec<Requirement>, EscalationReason> {
    let mut met = Vec::new();
    for req in Requirement::ALL {
        if !required.contains(&req) {
            continue;
        }
        let ok = match req {
            Requirement::ParentArtifact => lane.artifact_tracked && !lane.worktree_unknown,
            Requirement::ParentReport => lane.report_present,
            // EVERY declared task, not any of them, and only `green`.
            //
            // Two traps in one line. `any` would let a stage that runs clippy
            // and nextest advance on clippy alone — reachable whenever
            // `validate_on_exit` is off, because then this check is the only
            // guard. And "not a failure" is not "passed": an environment error
            // establishes nothing, so a lane whose tests never ran must not
            // advance as though they had. Delegating to `validation_state`
            // keeps both rules defined in exactly one place.
            //
            // And a stage that declares NO tasks has validated nothing: the
            // vacuous `AllGreen` must not satisfy a gate that asks for a
            // passing result (config validation refuses that chart, but a
            // config can be loaded without an explicit validate pass, and the
            // spec says such a lane does not move).
            Requirement::ValidationGreen => {
                !declared.is_empty()
                    && matches!(validation_state(lane, declared), ValidationState::AllGreen)
            }
            Requirement::Approval => lane_state_for(
                lane.approval.as_ref(),
                &lane.head_sha,
                now_ms,
                sup.approval_ttl_secs,
            )
            .is_live(),
        };
        if !ok {
            return Err(unmet(lane, req, declared, sup));
        }
        met.push(req);
    }
    Ok(met)
}

/// Turn an unmet requirement into the escalation that best explains it.
///
/// A missing approval is categorically different from a missing artifact: the
/// first is the pipeline working as designed and waiting for a person, the
/// second is a broken handoff. Only the first rings the doorbell.
fn unmet(
    lane: &LaneFacts,
    req: Requirement,
    declared: &[&str],
    sup: &Supervisor,
) -> EscalationReason {
    match req {
        Requirement::Approval => EscalationReason::AwaitingApproval {
            stage: lane.stage.clone(),
            commit_sha: lane.head_sha.clone(),
        },
        Requirement::ValidationGreen if declared.is_empty() => {
            EscalationReason::ValidationTasksMissing {
                stage: lane.stage.clone(),
            }
        }
        // With tasks declared, config validation refuses this combination,
        // but a chart can be loaded without an explicit validate pass.
        // Calling it a broken handoff would point the reader at the work
        // instead of at the setting.
        Requirement::ValidationGreen if !sup.validate_on_exit => {
            EscalationReason::ValidationNotPermitted {
                stage: lane.stage.clone(),
            }
        }
        other => EscalationReason::HandoffIncomplete { missing: other },
    }
}

/// Do two RECORDED commit strings name the same commit?
///
/// Exact case-sensitive equality after trimming, deliberately **unlike**
/// [`crate::pipeline_approval`]'s prefix-aware comparison, and the difference
/// is the point:
///
/// * an **approval** may be typed by a person, who has a `rev-parse --short`
///   sha to hand, so it must match a full tip by prefix;
/// * a **validation record** is written by machine from the full tip, and is
///   keyed in SQLite on exact `commit_sha` equality.
///
/// Matching those reads by prefix while writing them by equality is an
/// asymmetry with a live failure mode: if any writer ever recorded an
/// abbreviated sha, every run would insert a *new* row at `attempts = 1`, the
/// newest would always be found, the retry budget would never be reached, and
/// the lane would re-validate forever. Exact matching here keeps read and write
/// keyed identically.
///
/// The comparison is also case-sensitive, for the same reason: SQLite's
/// UNIQUE key on `commit_sha` is exact, so a case-folding read would find a
/// row that every write misses. Surrounding whitespace is trimmed here and on
/// write (`Db::record_validation`), so both sides see the same key.
///
/// An empty or too-short string matches nothing — an unrecorded commit must
/// never read as "matches the current tip".
fn commit_matches(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a.len() < crate::pipeline_approval::MIN_SHA_PREFIX
        || b.len() < crate::pipeline_approval::MIN_SHA_PREFIX
    {
        return false;
    }
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_pipeline::{OnBlocked, PipelineStage};

    const NOW: i64 = 1_700_000_000_000;
    const HEAD: &str = "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901";
    const OLD: &str = "1111111111111111111111111111111111111111";

    fn stage(name: &str, next: Option<&str>) -> PipelineStage {
        PipelineStage {
            name: name.into(),
            agent: "codex".into(),
            prompt: "row {row}: run thegn dispatch report".into(),
            next: next.map(str::to_string),
            ..Default::default()
        }
    }

    /// A two-stage chart: `code` validates and hands to `review`, which
    /// requires an approval of `code`'s output. `review` is terminal.
    fn chart() -> Pipeline {
        let mut code = stage("code", Some("review"));
        code.validate = vec!["nextest".into()];
        let mut review = stage("review", None);
        review.requires = vec!["parent_artifact".into(), "approval".into()];
        Pipeline {
            stages: vec![code, review],
            ..Default::default()
        }
    }

    fn sup() -> Supervisor {
        Supervisor {
            enabled: true,
            ..Default::default()
        }
    }

    fn lane(stage: &str) -> LaneFacts {
        LaneFacts {
            row: 677,
            issue_id: "linear:THE-407".into(),
            stage: stage.into(),
            status: AgentDispatchStatus::Done,
            worker_live: false,
            head_sha: HEAD.into(),
            merged_into_target: false,
            merge_ancestry_unknown: false,
            enqueued: false,
            artifact_tracked: true,
            worktree_unknown: false,
            report_present: true,
            validations: vec![],
            approval: None,
            child_stages: vec![],
        }
    }

    fn green(task: &str, sha: &str) -> ValidationRecord {
        ValidationRecord {
            task: task.into(),
            class: ValidationClass::Green,
            commit_sha: sha.into(),
            attempts: 1,
        }
    }

    fn approval(sha: &str) -> Approval {
        Approval {
            issue_id: "linear:THE-407".into(),
            stage: "code".into(),
            commit_sha: sha.into(),
            approver: "blake".into(),
            note: None,
            granted_at_ms: NOW - 1_000,
            expires_at_ms: None,
            revoked_at_ms: None,
        }
    }

    fn approval_for_stage(stage: &str, sha: &str) -> Approval {
        Approval {
            stage: stage.into(),
            ..approval(sha)
        }
    }

    fn one(lane: LaneFacts) -> SuperviseAction {
        plan(&[lane], &chart(), &sup(), NOW)
            .pop()
            .expect("one action")
    }

    /// Stable legacy-chart inputs and full planner outputs shared with later
    /// planner parity suites. Case names identify the source chart and facts so
    /// another planner can consume the same inputs without recreating them.
    struct LegacyGolden {
        name: &'static str,
        pipeline: Pipeline,
        lane: LaneFacts,
        supervisor: Supervisor,
        now_ms: i64,
        expected: SuperviseAction,
    }

    fn legacy_goldens() -> Vec<LegacyGolden> {
        let mut architect = stage("architect", Some("code"));
        architect.agent = "architect".into();
        architect.concurrency = 1;
        architect.timeout_secs = 1800;
        architect.exec_env = Some("sprites".into());
        architect.on_blocked = OnBlocked::Escalate;
        let mut code = stage("code", Some("review"));
        code.agent = "coder".into();
        code.concurrency = 3;
        code.timeout_secs = 3600;
        code.on_blocked = OnBlocked::Park;
        code.harness = Some("pi".into());
        code.model = Some("model-proxy/fast".into());
        code.permissions = vec![
            "Read".into(),
            "Edit".into(),
            "Bash".into(),
            "Grep".into(),
            "Glob".into(),
        ];
        code.env.insert(
            "CLAUDE_CONFIG_DIR".into(),
            "file:~/.thegn/accounts/bulk".into(),
        );
        code.validate = vec!["clippy".into(), "nextest".into()];
        let mut review = stage("review", None);
        review.agent = "reviewer".into();
        review.concurrency = 1;
        review.timeout_secs = 1800;
        review.on_blocked = OnBlocked::Escalate;
        review.requires = vec![
            "parent_artifact".into(),
            "validation:green".into(),
            "approval".into(),
        ];

        let example_chart = Pipeline {
            exec_env: Some("sprites".into()),
            stages: vec![architect, code, review],
            ..Default::default()
        };

        let mut skill_architect = stage("architect", Some("code"));
        skill_architect.agent = "pipeline-worker".into();
        skill_architect.model = Some("claude-opus-5".into());
        skill_architect.on_blocked = OnBlocked::Escalate;
        let mut skill_code = stage("code", Some("review"));
        skill_code.agent = "pipeline-worker".into();
        skill_code.concurrency = 3;
        skill_code.on_blocked = OnBlocked::Park;
        let mut skill_review = stage("review", None);
        skill_review.agent = "pipeline-worker".into();
        skill_review.model = Some("claude-opus-5".into());
        skill_review.on_blocked = OnBlocked::Escalate;
        let pipeline_skill_chart = Pipeline {
            stages: vec![skill_architect, skill_code, skill_review],
            ..Default::default()
        };

        let mut pipeline_skill_pi_chart = pipeline_skill_chart.clone();
        pipeline_skill_pi_chart.stages[1].harness = Some("pi".into());
        pipeline_skill_pi_chart.stages[1].model = Some("model-proxy/fast".into());

        let fixup_chart = Pipeline {
            stages: vec![stage("integration-fixup", None)],
            ..Default::default()
        };

        let mut gated_no_validation = chart();
        gated_no_validation.stages[0].validate.clear();
        let mut two_task_validation_only = chart();
        two_task_validation_only.stages[0].validate = vec!["clippy".into(), "nextest".into()];
        two_task_validation_only.stages[1].requires = vec!["validation:green".into()];
        let mut one_task_validation_only = chart();
        one_task_validation_only.stages[1].requires = vec!["validation:green".into()];
        let mut validation_then_ungated = chart();
        validation_then_ungated.stages[1].requires.clear();
        let artifact_only_chart = Pipeline {
            stages: vec![stage("code", Some("review")), {
                let mut review = stage("review", None);
                review.requires = vec!["parent_artifact".into()];
                review
            }],
            ..Default::default()
        };

        // The help example's mixed-harness chart has an ungated code -> review
        // edge; launch overrides do not change planner actions.
        let mut mixed_code = stage("code", Some("review"));
        mixed_code.agent = "pipeline-pi".into();
        mixed_code.concurrency = 3;
        mixed_code.model = Some("model-proxy/fast".into());
        let mut mixed_review = stage("review", None);
        mixed_review.agent = "pipeline-pi".into();
        mixed_review.harness = Some("claude".into());
        mixed_review.model = Some("claude-opus-5".into());
        let mixed_harness_chart = Pipeline {
            stages: vec![mixed_code, mixed_review],
            ..Default::default()
        };

        // The maintenance batch declares one edge to the ordinary `code`
        // stage. Its other stages are explicitly dispatched and terminal.
        let mut maintenance_investigate = stage("maintenance-investigate", Some("code"));
        maintenance_investigate.agent = "pipeline-architect".into();
        maintenance_investigate.concurrency = 2;
        maintenance_investigate.timeout_secs = 3600;
        maintenance_investigate.on_blocked = OnBlocked::Park;
        let mut maintenance_revision = stage("maintenance-plan-revision", None);
        maintenance_revision.agent = "pipeline-architect".into();
        maintenance_revision.concurrency = 2;
        maintenance_revision.timeout_secs = 7200;
        maintenance_revision.on_blocked = OnBlocked::Park;
        let mut maintenance_code = stage("maintenance-code", None);
        maintenance_code.agent = "pipeline-coder".into();
        maintenance_code.concurrency = 3;
        maintenance_code.timeout_secs = 7200;
        maintenance_code.on_blocked = OnBlocked::Park;
        let mut maintenance_adversarial = stage("maintenance-adversarial", None);
        maintenance_adversarial.agent = "pipeline-reviewer".into();
        maintenance_adversarial.concurrency = 2;
        maintenance_adversarial.timeout_secs = 7200;
        maintenance_adversarial.on_blocked = OnBlocked::Park;
        let maintained_batch_chart = Pipeline {
            stages: vec![
                maintenance_investigate,
                maintenance_revision,
                maintenance_code,
                maintenance_adversarial,
                stage("code", Some("review")),
                stage("review", None),
            ],
            ..Default::default()
        };

        let mut validation_failed = lane("code");
        validation_failed.validations = vec![
            green("clippy", HEAD),
            ValidationRecord {
                task: "nextest".into(),
                class: ValidationClass::TestFailure,
                commit_sha: HEAD.into(),
                attempts: 1,
            },
        ];

        let mut parked = lane("code");
        parked.status = AgentDispatchStatus::WaitingHuman;

        let mut code_green = lane("code");
        code_green.validations = vec![green("clippy", HEAD), green("nextest", HEAD)];
        code_green.approval = Some(approval(HEAD));

        let mut missing_requirement = lane("code");
        missing_requirement.validations = vec![green("clippy", HEAD), green("nextest", HEAD)];
        missing_requirement.artifact_tracked = false;

        let mixed_green = lane("code");

        let maintenance_investigate_lane = lane("maintenance-investigate");
        let mut maintenance_revision_lane = lane("maintenance-plan-revision");
        maintenance_revision_lane.approval =
            Some(approval_for_stage("maintenance-plan-revision", HEAD));
        let mut maintenance_code_lane = lane("maintenance-code");
        maintenance_code_lane.approval = Some(approval_for_stage("maintenance-code", HEAD));
        let mut maintenance_adversarial_lane = lane("maintenance-adversarial");
        maintenance_adversarial_lane.approval =
            Some(approval_for_stage("maintenance-adversarial", HEAD));
        let mut gated_lane = lane("code");
        gated_lane.approval = Some(approval(HEAD));
        let mut one_task_green_lane = lane("code");
        one_task_green_lane.validations = vec![green("nextest", HEAD)];
        let mut validation_then_ungated_lane = lane("code");
        validation_then_ungated_lane.validations = vec![green("nextest", HEAD)];
        let artifact_only_lane = lane("code");

        let mut missing_next_chart = chart();
        missing_next_chart.stages[0].next = Some("adversarial".into());
        let mut missing_next_lane = lane("code");
        missing_next_lane.validations = vec![green("nextest", HEAD)];

        vec![
            LegacyGolden {
                name: "config-example-architect-to-code",
                pipeline: example_chart.clone(),
                lane: lane("architect"),
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "code".into(),
                    authorized_by: Authorization::default(),
                },
            },
            LegacyGolden {
                name: "pipeline-skill-architect-to-code",
                pipeline: pipeline_skill_chart.clone(),
                lane: lane("architect"),
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "code".into(),
                    authorized_by: Authorization::default(),
                },
            },
            LegacyGolden {
                name: "pipeline-skill-code-to-review",
                pipeline: pipeline_skill_chart,
                lane: lane("code"),
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "review".into(),
                    authorized_by: Authorization::default(),
                },
            },
            LegacyGolden {
                name: "config-example-validation-owed-in-task-order",
                pipeline: example_chart.clone(),
                lane: lane("code"),
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Validate {
                    row: 677,
                    tasks: vec!["clippy".into(), "nextest".into()],
                    commit_sha: HEAD.into(),
                },
            },
            LegacyGolden {
                name: "supervisor-test-validation-preserves-declared-task-order",
                pipeline: {
                    let mut pipeline = chart();
                    pipeline.stages[0].validate = vec!["zeta".into(), "alpha".into()];
                    pipeline
                },
                lane: lane("code"),
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Validate {
                    row: 677,
                    tasks: vec!["zeta".into(), "alpha".into()],
                    commit_sha: HEAD.into(),
                },
            },
            LegacyGolden {
                name: "config-example-validation-failed",
                pipeline: example_chart.clone(),
                lane: validation_failed,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Escalate {
                    row: 677,
                    why: EscalationReason::ValidationFailed {
                        task: "nextest".into(),
                        class: ValidationClass::TestFailure,
                    },
                },
            },
            LegacyGolden {
                name: "config-example-parked-validation",
                pipeline: example_chart.clone(),
                lane: parked,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Validate {
                    row: 677,
                    tasks: vec!["clippy".into(), "nextest".into()],
                    commit_sha: HEAD.into(),
                },
            },
            LegacyGolden {
                name: "supervisor-test-code-review-missing-parent-artifact",
                pipeline: chart(),
                lane: missing_requirement,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Escalate {
                    row: 677,
                    why: EscalationReason::HandoffIncomplete {
                        missing: Requirement::ParentArtifact,
                    },
                },
            },
            LegacyGolden {
                name: "supervisor-test-missing-next-stage",
                pipeline: missing_next_chart,
                lane: missing_next_lane,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Escalate {
                    row: 677,
                    why: EscalationReason::StageMissing {
                        name: "adversarial".into(),
                    },
                },
            },
            LegacyGolden {
                name: "config-example-validation-green-code-to-review",
                pipeline: example_chart.clone(),
                lane: code_green.clone(),
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "review".into(),
                    authorized_by: vec![
                        Requirement::ParentArtifact,
                        Requirement::ValidationGreen,
                        Requirement::Approval,
                    ]
                    .into(),
                },
            },
            LegacyGolden {
                name: "supervisor-test-gated-code-review-no-validation-tasks",
                pipeline: gated_no_validation,
                lane: gated_lane,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "review".into(),
                    authorized_by: vec![Requirement::ParentArtifact, Requirement::Approval].into(),
                },
            },
            LegacyGolden {
                name: "supervisor-test-two-task-validation-only-gate-disabled-validation",
                pipeline: two_task_validation_only,
                lane: lane("code"),
                supervisor: Supervisor {
                    validate_on_exit: false,
                    ..sup()
                },
                now_ms: NOW,
                expected: SuperviseAction::Escalate {
                    row: 677,
                    why: EscalationReason::ValidationNotPermitted {
                        stage: "code".into(),
                    },
                },
            },
            LegacyGolden {
                name: "supervisor-test-one-task-validation-only-gate-owed",
                pipeline: one_task_validation_only.clone(),
                lane: lane("code"),
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Validate {
                    row: 677,
                    tasks: vec!["nextest".into()],
                    commit_sha: HEAD.into(),
                },
            },
            LegacyGolden {
                name: "supervisor-test-one-task-validation-only-gate-green",
                pipeline: one_task_validation_only.clone(),
                lane: one_task_green_lane,
                supervisor: Supervisor {
                    validate_on_exit: false,
                    ..sup()
                },
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "review".into(),
                    authorized_by: vec![Requirement::ValidationGreen].into(),
                },
            },
            LegacyGolden {
                name: "supervisor-test-one-task-validation-only-gate-disabled-validation",
                pipeline: one_task_validation_only,
                lane: lane("code"),
                supervisor: Supervisor {
                    validate_on_exit: false,
                    ..sup()
                },
                now_ms: NOW,
                expected: SuperviseAction::Escalate {
                    row: 677,
                    why: EscalationReason::ValidationNotPermitted {
                        stage: "code".into(),
                    },
                },
            },
            LegacyGolden {
                name: "supervisor-test-validation-followed-by-ungated-review",
                pipeline: validation_then_ungated,
                lane: validation_then_ungated_lane,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "review".into(),
                    authorized_by: Authorization::default(),
                },
            },
            LegacyGolden {
                name: "host-supervisor-test-artifact-only-review-gate",
                pipeline: artifact_only_chart,
                lane: artifact_only_lane,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "review".into(),
                    authorized_by: vec![Requirement::ParentArtifact].into(),
                },
            },
            LegacyGolden {
                name: "maintenance-batch-investigate-to-ordinary-code",
                pipeline: maintained_batch_chart.clone(),
                lane: maintenance_investigate_lane,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "code".into(),
                    authorized_by: Authorization::default(),
                },
            },
            LegacyGolden {
                name: "maintenance-batch-explicit-plan-revision-enqueue",
                pipeline: maintained_batch_chart.clone(),
                lane: maintenance_revision_lane,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Enqueue {
                    row: 677,
                    commit_sha: HEAD.into(),
                    authorized_by: vec![Requirement::Approval].into(),
                },
            },
            LegacyGolden {
                name: "maintenance-batch-explicit-code-enqueue",
                pipeline: maintained_batch_chart.clone(),
                lane: maintenance_code_lane,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Enqueue {
                    row: 677,
                    commit_sha: HEAD.into(),
                    authorized_by: vec![Requirement::Approval].into(),
                },
            },
            LegacyGolden {
                name: "maintenance-batch-explicit-adversarial-enqueue",
                pipeline: maintained_batch_chart,
                lane: maintenance_adversarial_lane,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Enqueue {
                    row: 677,
                    commit_sha: HEAD.into(),
                    authorized_by: vec![Requirement::Approval].into(),
                },
            },
            LegacyGolden {
                name: "pipeline-skill-code-only-pi-override",
                pipeline: pipeline_skill_pi_chart,
                lane: lane("code"),
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "review".into(),
                    authorized_by: Authorization::default(),
                },
            },
            LegacyGolden {
                name: "help-mixed-harness-code-to-review-ungated",
                pipeline: mixed_harness_chart,
                lane: mixed_green,
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Advance {
                    row: 677,
                    next_stage: "review".into(),
                    authorized_by: Authorization::default(),
                },
            },
            LegacyGolden {
                name: "config-example-integration-fixup-terminal-enqueue",
                pipeline: fixup_chart,
                lane: {
                    let mut lane = lane("integration-fixup");
                    lane.approval = Some(approval_for_stage("integration-fixup", HEAD));
                    lane
                },
                supervisor: sup(),
                now_ms: NOW,
                expected: SuperviseAction::Enqueue {
                    row: 677,
                    commit_sha: HEAD.into(),
                    authorized_by: vec![Requirement::Approval].into(),
                },
            },
        ]
    }

    #[test]
    fn legacy_chart_fixtures_produce_their_full_golden_actions() {
        for fixture in legacy_goldens() {
            let actual = plan(
                std::slice::from_ref(&fixture.lane),
                &fixture.pipeline,
                &fixture.supervisor,
                fixture.now_ms,
            );
            assert_eq!(
                actual,
                vec![fixture.expected],
                "legacy chart golden {}",
                fixture.name
            );
        }
    }

    // --- the three exclusions a bash prototype learned the hard way ----------

    #[test]
    fn a_landed_lane_is_left_alone() {
        // A merged lane shows no diff against the target, so every later test
        // reads it as an empty change. A prototype filed four already-landed
        // lanes as findings needing review; this is the guard.
        let mut l = lane("code");
        l.merged_into_target = true;
        l.validations.clear();
        let action = one(l);
        assert_eq!(action.token(), "hold");
        assert!(!action.is_mutating());
    }

    #[test]
    fn a_lane_with_unresolved_ancestry_is_held() {
        let mut l = lane("code");
        l.merge_ancestry_unknown = true;
        let action = one(l);
        assert_eq!(action.token(), "hold");
        assert!(!action.is_mutating());
    }

    #[test]
    fn a_live_worker_is_never_disturbed() {
        let mut l = lane("code");
        l.worker_live = true;
        assert_eq!(one(l).token(), "hold");
    }

    #[test]
    fn a_row_with_no_exit_stamp_counts_as_live() {
        // Documented contract of `LaneFacts::worker_live`: the caller maps
        // "unknown" onto `true`, because validating work that is still being
        // written is worse than validating it late.
        let mut l = lane("code");
        l.worker_live = true; // what the caller writes when there is no stamp
        l.status = AgentDispatchStatus::Running;
        assert_eq!(one(l).token(), "hold");
    }

    #[test]
    fn a_lane_whose_head_cannot_be_resolved_is_held_not_escalated() {
        // Rows from finished batches whose worktrees were since removed. Every
        // later rule is a question about a tree; with no tree there is nothing
        // to decide and nothing to ask a person for. Without this guard the
        // planner asked reviewers to "approve ''" for sixty-odd dead rows.
        for head in ["", "   ", "4bab"] {
            let mut l = lane("code");
            l.head_sha = head.into();
            let action = one(l);
            assert_eq!(action.token(), "hold", "head {head:?} produced {action:?}");
            assert!(!action.is_mutating());
        }
    }

    #[test]
    fn a_validation_is_not_repeated_for_the_same_tip() {
        // The keying bug: an earlier prototype keyed on (row, status) and
        // re-ran a nine-minute validation when the row moved running -> done.
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.child_stages = vec!["review".into()];
        assert_eq!(
            one(l).token(),
            "hold",
            "validation was re-run for an unchanged tip"
        );
    }

    #[test]
    fn a_validation_from_an_earlier_commit_does_not_count() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", OLD)];
        match one(l) {
            SuperviseAction::Validate {
                tasks, commit_sha, ..
            } => {
                assert_eq!(tasks, ["nextest"]);
                assert_eq!(commit_sha, HEAD);
            }
            other => panic!("stale validation was treated as current: {other:?}"),
        }
    }

    // --- validation ----------------------------------------------------------

    #[test]
    fn an_unvalidated_lane_is_validated_first() {
        match one(lane("code")) {
            SuperviseAction::Validate { row, tasks, .. } => {
                assert_eq!(row, 677);
                assert_eq!(tasks, ["nextest"]);
            }
            other => panic!("expected Validate, got {other:?}"),
        }
    }

    #[test]
    fn a_code_verdict_escalates_as_a_finding() {
        let mut l = lane("code");
        l.validations = vec![ValidationRecord {
            task: "nextest".into(),
            class: ValidationClass::TestFailure,
            commit_sha: HEAD.into(),
            attempts: 1,
        }];
        match one(l) {
            SuperviseAction::Escalate { why, .. } => {
                assert_eq!(why.token(), "validation-failed");
                assert!(!why.wants_primary(), "a finding is not a judgement request");
            }
            other => panic!("expected Escalate, got {other:?}"),
        }
    }

    #[test]
    fn an_environment_error_is_retried_then_reported_as_the_machine() {
        // The lesson from a gate that went red purely from CPU contention: an
        // environment failure must never be reported as a verdict about the
        // branch, and must be retried before it is reported at all.
        let mut l = lane("code");
        l.validations = vec![ValidationRecord {
            task: "nextest".into(),
            class: ValidationClass::EnvironmentError,
            commit_sha: HEAD.into(),
            attempts: 1,
        }];
        assert_eq!(
            one(l.clone()).token(),
            "validate",
            "a transient was not retried"
        );

        l.validations[0].attempts = MAX_VALIDATION_ATTEMPTS;
        match one(l) {
            SuperviseAction::Escalate { why, .. } => {
                assert_eq!(why.token(), "validation-unresolved");
                assert!(
                    why.explain().contains("not about the branch"),
                    "the escalation must not blame the code: {}",
                    why.explain()
                );
            }
            other => panic!("expected Escalate, got {other:?}"),
        }
    }

    #[test]
    fn a_stage_that_declares_no_validation_is_vacuously_green() {
        let mut p = chart();
        p.stages[0].validate.clear();
        let mut l = lane("code");
        l.approval = Some(approval(HEAD));
        let action = plan(&[l], &p, &sup(), NOW).pop().unwrap();
        assert_eq!(action.token(), "advance");
    }

    // --- the review gate -----------------------------------------------------

    #[test]
    fn a_green_lane_without_approval_asks_for_a_primary() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        match one(l) {
            SuperviseAction::Escalate { why, .. } => {
                assert_eq!(why.token(), "awaiting-approval");
                assert!(why.wants_primary(), "this is the doorbell and must ring");
                match why {
                    EscalationReason::AwaitingApproval { commit_sha, .. } => {
                        assert_eq!(commit_sha, HEAD, "must name the exact commit to review");
                    }
                    _ => unreachable!(),
                }
            }
            other => panic!("expected Escalate, got {other:?}"),
        }
    }

    #[test]
    fn a_green_approved_lane_advances_and_says_why() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval(HEAD));
        match one(l) {
            SuperviseAction::Advance {
                next_stage,
                authorized_by,
                ..
            } => {
                assert_eq!(next_stage, "review");
                assert_eq!(
                    authorized_by.met(),
                    [Requirement::ParentArtifact, Requirement::Approval]
                );
                assert!(!authorized_by.is_ungated());
            }
            other => panic!("expected Advance, got {other:?}"),
        }
    }

    #[test]
    fn an_approval_of_an_earlier_commit_does_not_advance_the_lane() {
        // THE test of the programme: approve, then one more commit lands on the
        // lane. The supervisor must stop.
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval(OLD));
        let action = one(l);
        assert!(
            !action.is_mutating(),
            "a superseded approval advanced the lane: {action:?}"
        );
        assert_eq!(action.token(), "escalate");
    }

    #[test]
    fn a_revoked_approval_does_not_advance_the_lane() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        let mut a = approval(HEAD);
        a.revoked_at_ms = Some(NOW - 1);
        l.approval = Some(a);
        assert!(!one(l).is_mutating());
    }

    #[test]
    fn a_lapsed_approval_does_not_advance_the_lane() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        let mut a = approval(HEAD);
        a.granted_at_ms = NOW - 10_000_000;
        l.approval = Some(a);
        let mut s = sup();
        s.approval_ttl_secs = 60;
        let action = plan(&[l], &chart(), &s, NOW).pop().unwrap();
        assert!(!action.is_mutating());
    }

    #[test]
    fn validation_green_needs_every_declared_task_not_merely_one() {
        // Reachable whenever `validate_on_exit` is off, because then the
        // requirement check is the only guard. A stage running clippy AND
        // nextest must not advance on clippy alone.
        let mut p = chart();
        p.stages[0].validate = vec!["clippy".into(), "nextest".into()];
        p.stages[1].requires = vec!["validation:green".into()];
        let mut s = sup();
        s.validate_on_exit = false;

        let mut l = lane("code");
        l.validations = vec![green("clippy", HEAD)];
        let action = plan(&[l.clone()], &p, &s, NOW).pop().unwrap();
        assert!(
            !action.is_mutating(),
            "one green task of two authorized a transition: {action:?}"
        );

        l.validations.push(green("nextest", HEAD));
        assert_eq!(plan(&[l], &p, &s, NOW).pop().unwrap().token(), "advance");
    }

    #[test]
    fn an_environment_error_never_satisfies_validation_green() {
        // "not a failure" is not "passed".
        let mut p = chart();
        p.stages[1].requires = vec!["validation:green".into()];
        let mut l = lane("code");
        l.validations = vec![ValidationRecord {
            task: "nextest".into(),
            class: ValidationClass::EnvironmentError,
            commit_sha: HEAD.into(),
            attempts: MAX_VALIDATION_ATTEMPTS,
        }];
        let action = plan(&[l], &p, &sup(), NOW).pop().unwrap();
        assert!(!action.is_mutating());
    }

    #[test]
    fn a_required_validation_nobody_may_run_names_the_setting_not_the_work() {
        // With `validate_on_exit = false` nothing ever records a result, so a
        // `validation:green` requirement is permanently unmet. Reporting that
        // as a broken handoff points the reader at the lane's work; the fault
        // is in the configuration, and the message has to say so.
        let mut p = chart();
        p.stages[1].requires = vec!["validation:green".into()];
        let mut s = sup();
        s.validate_on_exit = false;
        let l = lane("code");
        match plan(&[l], &p, &s, NOW).pop().unwrap() {
            SuperviseAction::Escalate { why, .. } => {
                assert_eq!(why.token(), "validation-not-permitted");
                let msg = why.explain();
                assert!(msg.contains("validate_on_exit"), "{msg}");
                assert!(
                    !msg.contains("handoff"),
                    "blamed the work instead of the setting: {msg}"
                );
            }
            other => panic!("expected Escalate, got {other:?}"),
        }
    }

    #[test]
    fn an_incomplete_handoff_is_reported_as_broken_not_as_awaiting_a_person() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.artifact_tracked = false;
        l.approval = Some(approval(HEAD));
        match one(l) {
            SuperviseAction::Escalate { why, .. } => {
                assert_eq!(why.token(), "handoff-incomplete");
                assert!(!why.wants_primary());
            }
            other => panic!("expected Escalate, got {other:?}"),
        }
    }

    #[test]
    fn unknown_worktree_snapshot_is_not_a_parent_artifact() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval(HEAD));
        l.artifact_tracked = true;
        let mut l2 = l.clone();
        l.worktree_unknown = true;
        match one(l) {
            SuperviseAction::Escalate { why, .. } => {
                assert_eq!(why.token(), "handoff-incomplete");
            }
            other => panic!("expected Escalate, got {other:?}"),
        }
        l2.worktree_unknown = false;
        assert!(!matches!(one(l2), SuperviseAction::Escalate { .. }));
    }

    // --- transitions ---------------------------------------------------------

    #[test]
    fn a_stage_is_never_dispatched_twice() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval(HEAD));
        l.child_stages = vec!["review".into()];
        assert_eq!(one(l).token(), "hold");
    }

    #[test]
    fn an_unclosed_stage_does_not_advance() {
        let mut l = lane("code");
        l.status = AgentDispatchStatus::WaitingHuman;
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval(HEAD));
        let action = one(l);
        assert!(!action.is_mutating(), "a parked row advanced: {action:?}");
    }

    #[test]
    fn a_parked_row_is_still_validated_because_that_is_what_unparks_it() {
        let mut l = lane("code");
        l.status = AgentDispatchStatus::WaitingHuman;
        assert_eq!(one(l).token(), "validate");
    }

    #[test]
    fn a_terminal_row_a_person_closed_is_left_alone() {
        for status in [
            AgentDispatchStatus::Failed,
            AgentDispatchStatus::Abandoned,
            AgentDispatchStatus::Merged,
        ] {
            let mut l = lane("code");
            l.status = status;
            assert_eq!(one(l).token(), "hold", "{status:?} was not left alone");
        }
    }

    #[test]
    fn a_closed_lane_disposition_is_left_alone() {
        for status in [
            AgentDispatchStatus::Landed,
            AgentDispatchStatus::Superseded,
            AgentDispatchStatus::Keep,
        ] {
            let mut l = lane("code");
            l.status = status;
            let action = one(l);
            assert_eq!(
                action.token(),
                "hold",
                "{status:?} was validated or acted on: {action:?}"
            );
            assert!(!action.is_mutating());
        }
    }

    #[test]
    fn an_unrecognized_status_is_left_alone() {
        let mut l = lane("code");
        l.status = AgentDispatchStatus::Unknown;
        let action = one(l);
        assert_eq!(action.token(), "hold", "{action:?}");
        assert!(!action.is_mutating());
    }

    #[test]
    fn a_next_that_names_nothing_escalates_rather_than_guessing() {
        let mut p = chart();
        p.stages[0].next = Some("adversarial".into());
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        match plan(&[l], &p, &sup(), NOW).pop().unwrap() {
            SuperviseAction::Escalate { why, .. } => assert_eq!(why.token(), "stage-missing"),
            other => panic!("expected Escalate, got {other:?}"),
        }
    }

    #[test]
    fn a_row_whose_stage_left_the_chart_is_held_not_guessed_at() {
        let mut l = lane("investigate"); // not in `chart()`
        l.validations.clear();
        assert_eq!(one(l).token(), "hold");
    }

    // --- landing -------------------------------------------------------------

    #[test]
    fn a_terminal_stage_enqueues_rather_than_landing_itself() {
        let mut l = lane("review");
        l.approval = Some(approval(HEAD));
        match one(l) {
            SuperviseAction::Enqueue {
                commit_sha,
                authorized_by,
                ..
            } => {
                assert_eq!(commit_sha, HEAD);
                assert!(authorized_by.met().contains(&Requirement::Approval));
            }
            other => panic!("expected Enqueue, got {other:?}"),
        }
    }

    #[test]
    fn a_terminal_stage_without_approval_does_not_enqueue() {
        let action = one(lane("review"));
        assert!(!action.is_mutating());
        assert_eq!(action.token(), "escalate");
    }

    #[test]
    fn an_already_enqueued_lane_is_not_enqueued_twice() {
        let mut l = lane("review");
        l.enqueued = true;
        l.approval = Some(approval(HEAD));
        assert_eq!(one(l).token(), "hold");
    }

    // --- the switches --------------------------------------------------------

    #[test]
    fn switching_advance_off_stops_transitions_but_not_observation() {
        let mut s = sup();
        s.advance = false;
        let mut l = lane("code");
        l.approval = Some(approval(HEAD));
        // Validation still runs …
        assert_eq!(
            plan(&[l.clone()], &chart(), &s, NOW).pop().unwrap().token(),
            "validate"
        );
        // … and once green, nothing moves.
        l.validations = vec![green("nextest", HEAD)];
        let action = plan(&[l], &chart(), &s, NOW).pop().unwrap();
        assert_eq!(action.token(), "hold");
        assert!(!action.is_mutating());
    }

    #[test]
    fn switching_land_off_stops_enqueueing() {
        let mut s = sup();
        s.land = false;
        let mut l = lane("review");
        l.approval = Some(approval(HEAD));
        assert!(!plan(&[l], &chart(), &s, NOW).pop().unwrap().is_mutating());
    }

    #[test]
    fn switching_validation_off_skips_straight_to_the_gate() {
        let mut s = sup();
        s.validate_on_exit = false;
        let mut l = lane("code");
        l.approval = Some(approval(HEAD));
        // No validation record at all, yet the requirement set here does not
        // include `validation:green`, so the transition is authorized.
        assert_eq!(
            plan(&[l], &chart(), &s, NOW).pop().unwrap().token(),
            "advance"
        );
    }

    // --- shape ---------------------------------------------------------------

    #[test]
    fn every_lane_gets_exactly_one_action_in_input_order() {
        // A plan that silently omits a lane is indistinguishable from one that
        // never saw it.
        let lanes = vec![lane("code"), lane("review"), lane("code")];
        let rows: Vec<i64> = lanes.iter().map(|l| l.row).collect();
        let actions = plan(&lanes, &chart(), &sup(), NOW);
        assert_eq!(actions.len(), lanes.len());
        assert_eq!(
            actions.iter().map(SuperviseAction::row).collect::<Vec<_>>(),
            rows
        );
    }

    #[test]
    fn planning_is_idempotent_over_unchanged_facts() {
        let lanes = vec![lane("code"), lane("review")];
        let a = plan(&lanes, &chart(), &sup(), NOW);
        let b = plan(&lanes, &chart(), &sup(), NOW);
        assert_eq!(a, b);
    }

    #[test]
    fn an_ungated_transition_says_so_rather_than_rendering_as_nothing() {
        // Found by running the planner against a real chart: a stage that
        // declares no `requires` advances authorized by an empty set, and a
        // bare `join(", ")` printed `authorized by: ` — which reads as a
        // rendering bug rather than as what it is, the most consequential thing
        // a chart can say. The empty case must be spelled out.
        let mut p = chart();
        p.stages[1].requires.clear();
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        match plan(&[l], &p, &sup(), NOW).pop().unwrap() {
            SuperviseAction::Advance { authorized_by, .. } => {
                assert!(authorized_by.is_ungated());
                assert!(
                    authorized_by.describe().contains("ungated"),
                    "an ungated transition rendered as {:?}",
                    authorized_by.describe()
                );
                assert!(!authorized_by.describe().trim().is_empty());
            }
            other => panic!("expected Advance, got {other:?}"),
        }
    }

    #[test]
    fn a_mutating_action_carries_exactly_the_requirements_its_target_declared() {
        // The real invariant: `authorized_by` is neither more nor less than the
        // set the operator wrote down and the planner then verified. Swept over
        // a matrix so a future variant cannot slip through.
        let mut cases = Vec::new();
        for approved in [None, Some(approval(HEAD)), Some(approval(OLD))] {
            for tracked in [true, false] {
                for validated in [true, false] {
                    let mut l = lane("code");
                    l.approval = approved.clone();
                    l.artifact_tracked = tracked;
                    if validated {
                        l.validations = vec![green("nextest", HEAD)];
                    }
                    cases.push(l.clone());
                    l.stage = "review".into();
                    cases.push(l);
                }
            }
        }
        let p = chart();
        let s = sup();
        for action in plan(&cases, &p, &s, NOW) {
            let expected: Vec<Requirement> = match &action {
                // Advancing INTO `review` is gated by `review`'s own requires.
                SuperviseAction::Advance { next_stage, .. } => p
                    .stage(next_stage)
                    .expect("next stage is configured")
                    .parsed_requires()
                    .expect("chart gates are well-formed"),
                // Landing is gated by the chart-wide land gate.
                SuperviseAction::Enqueue { .. } => {
                    s.parsed_land_requires().expect("land gate is well-formed")
                }
                _ => continue,
            };
            let got = match &action {
                SuperviseAction::Advance { authorized_by, .. }
                | SuperviseAction::Enqueue { authorized_by, .. } => authorized_by,
                _ => unreachable!(),
            };
            assert_eq!(
                got.met(),
                expected.as_slice(),
                "a mutating action's authorization did not match what its target declared: {action:?}"
            );
        }
    }

    #[test]
    fn a_short_sha_approval_never_advances_a_lane() {
        // A 7-char approval could be matched by a worker-ground commit sharing
        // its prefix, so a lane's approval must name the full head exactly.
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval("4babb09"));
        assert_ne!(one(l).token(), "advance");
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval(HEAD));
        assert_eq!(one(l).token(), "advance");
    }

    #[test]
    fn a_validation_recorded_against_a_short_sha_is_not_treated_as_current() {
        // The opposite rule, and the reason for it: validation records are
        // machine-written from the full tip and keyed on exact equality in
        // SQLite. Matching them by prefix while writing them by equality would
        // let every run insert a fresh `attempts = 1` row, so the retry budget
        // would never be reached and the lane would re-validate forever.
        let mut l = lane("code");
        l.validations = vec![green("nextest", "4babb09")];
        let action = one(l);
        assert_eq!(action.token(), "validate");
    }

    #[test]
    fn a_validation_recorded_against_a_differently_cased_sha_is_not_current() {
        // Storage keys on exact `commit_sha` equality, so a case-folding read
        // would find a row every write misses: each run would insert a fresh
        // `attempts = 1` row and the retry budget would never be reached.
        let mut l = lane("code");
        l.validations = vec![green("nextest", &HEAD.to_ascii_uppercase())];
        assert_eq!(one(l).token(), "validate");
    }

    #[test]
    fn a_validation_whose_sha_differs_only_by_surrounding_whitespace_is_current() {
        let mut l = lane("code");
        l.validations = vec![green("nextest", &format!(" {HEAD}\n"))];
        l.child_stages = vec!["review".into()];
        assert_eq!(one(l).token(), "hold");
    }

    #[test]
    fn an_empty_recorded_commit_never_matches_the_current_tip() {
        // A prefix comparison against "" matches everything; that would make
        // every unrecorded validation look current.
        let mut l = lane("code");
        l.validations = vec![green("nextest", "")];
        assert_eq!(one(l).token(), "validate");
    }

    #[test]
    fn every_action_and_reason_has_a_distinct_token() {
        let actions = [
            SuperviseAction::Validate {
                row: 1,
                tasks: vec![],
                commit_sha: String::new(),
            },
            SuperviseAction::Advance {
                row: 1,
                next_stage: String::new(),
                authorized_by: Authorization::default(),
            },
            SuperviseAction::Enqueue {
                row: 1,
                commit_sha: String::new(),
                authorized_by: Authorization::default(),
            },
            SuperviseAction::Escalate {
                row: 1,
                why: EscalationReason::StageMissing {
                    name: String::new(),
                },
            },
            SuperviseAction::Hold { row: 1, why: "" },
        ];
        let mut t: Vec<&str> = actions.iter().map(SuperviseAction::token).collect();
        t.sort_unstable();
        let n = t.len();
        t.dedup();
        assert_eq!(n, t.len(), "two actions share a token");

        let reasons = [
            EscalationReason::ValidationFailed {
                task: "t".into(),
                class: ValidationClass::TestFailure,
            },
            EscalationReason::ValidationUnresolved {
                task: "t".into(),
                class: ValidationClass::EnvironmentError,
            },
            EscalationReason::AwaitingApproval {
                stage: "s".into(),
                commit_sha: HEAD.into(),
            },
            EscalationReason::HandoffIncomplete {
                missing: Requirement::ParentReport,
            },
            EscalationReason::ValidationNotPermitted {
                stage: "code".into(),
            },
            EscalationReason::ValidationTasksMissing {
                stage: "code".into(),
            },
            EscalationReason::StageMissing { name: "n".into() },
            EscalationReason::UnknownRequirement {
                gate: "stage \"review\" requires".into(),
                detail: "\"signed_release\" is not a known requirement".into(),
            },
        ];
        let mut rt: Vec<&str> = reasons.iter().map(EscalationReason::token).collect();
        rt.sort_unstable();
        let rn = rt.len();
        rt.dedup();
        assert_eq!(rn, rt.len(), "two reasons share a token");
        for r in &reasons {
            assert!(!r.explain().is_empty(), "{r:?} explains nothing");
        }
        // Exactly one reason is a request for judgement.
        assert_eq!(reasons.iter().filter(|r| r.wants_primary()).count(), 1);
    }

    // --- HUNT-core-74 regressions --------------------------------------------

    #[test]
    fn validation_green_is_not_met_by_a_stage_that_declares_no_tasks() {
        // `code` validates nothing, `review` asks for a passing result. The
        // vacuous AllGreen must not authorize the advance as `validation:green`.
        let code = stage("code", Some("review"));
        let mut review = stage("review", None);
        review.requires = vec!["validation:green".into()];
        let chart = Pipeline {
            stages: vec![code, review],
            ..Default::default()
        };
        for validate_on_exit in [true, false] {
            let s = Supervisor {
                validate_on_exit,
                ..sup()
            };
            let action = plan(&[lane("code")], &chart, &s, NOW).pop().unwrap();
            assert!(
                !action.is_mutating(),
                "validate_on_exit={validate_on_exit}: nothing was validated, yet {action:?}"
            );
            match action {
                SuperviseAction::Escalate { why, .. } => {
                    assert_eq!(why.token(), "validation-tasks-missing");
                    let message = why.explain();
                    assert!(message.contains("code"), "{message}");
                    assert!(message.contains("validate"), "{message}");
                    assert!(message.contains("no entries"), "{message}");
                }
                other => panic!("expected configuration escalation, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_unknown_advance_gate_is_a_configuration_refusal_even_when_all_known_facts_hold() {
        let mut p = chart();
        p.stages[1].requires = Requirement::ALL
            .iter()
            .map(|r| r.as_str().to_string())
            .chain(std::iter::once("signed_release".to_string()))
            .collect();
        let mut l = lane("code");
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval(HEAD));
        let action = plan(&[l], &p, &sup(), NOW).pop().unwrap();
        assert!(
            !action.is_mutating(),
            "an unknown requirement gate authorized a transition: {action:?}"
        );
        match action {
            SuperviseAction::Escalate { why, .. } => {
                assert_eq!(why.token(), "unknown-requirement");
                let message = why.explain();
                assert!(message.contains("signed_release"), "{message}");
                assert!(message.contains("configuration"), "{message}");
            }
            other => panic!("expected a configuration escalation, got {other:?}"),
        }
    }

    #[test]
    fn an_unknown_land_gate_is_a_configuration_refusal_even_when_all_known_facts_hold() {
        let mut p = chart();
        p.stages[1].validate = vec!["nextest".into()];
        let s = Supervisor {
            land_requires: Requirement::ALL
                .iter()
                .map(|r| r.as_str().to_string())
                .chain(std::iter::once("signed_release".to_string()))
                .collect(),
            ..sup()
        };
        let mut l = lane("review");
        l.validations = vec![green("nextest", HEAD)];
        l.approval = Some(approval_for_stage("review", HEAD));
        let action = plan(&[l], &p, &s, NOW).pop().unwrap();
        assert!(
            !action.is_mutating(),
            "an unknown land requirement gate authorized an enqueue: {action:?}"
        );
        match action {
            SuperviseAction::Escalate { why, .. } => {
                assert_eq!(why.token(), "unknown-requirement");
                let message = why.explain();
                assert!(message.contains("land_requires"), "{message}");
                assert!(message.contains("signed_release"), "{message}");
                assert!(message.contains("configuration"), "{message}");
            }
            other => panic!("expected a configuration escalation, got {other:?}"),
        }
    }

    #[test]
    fn an_explicitly_empty_gate_still_advances_and_enqueues_ungated() {
        let mut p = chart();
        p.stages[1].requires.clear();
        let mut code = lane("code");
        code.validations = vec![green("nextest", HEAD)];
        match plan(&[code], &p, &sup(), NOW).pop().unwrap() {
            SuperviseAction::Advance { authorized_by, .. } => {
                assert!(authorized_by.is_ungated());
            }
            other => panic!("expected an ungated Advance, got {other:?}"),
        }

        let s = Supervisor {
            land_requires: Vec::new(),
            ..sup()
        };
        let review = lane("review");
        match plan(&[review], &chart(), &s, NOW).pop().unwrap() {
            SuperviseAction::Enqueue { authorized_by, .. } => {
                assert!(authorized_by.is_ungated());
            }
            other => panic!("expected an ungated Enqueue, got {other:?}"),
        }
    }

    #[test]
    fn an_advanced_row_is_not_revalidated_when_the_shared_lane_moves() {
        // The child stage shares this row's worktree and has committed, so the
        // tip moved past the parent's green record. The parent has handed the
        // lane on: it must not run tasks in the child's live worktree.
        let mut l = lane("code");
        l.validations = vec![green("nextest", OLD)];
        l.child_stages = vec!["review".into()];
        let action = one(l);
        assert_eq!(action.token(), "hold", "{action:?}");
        assert!(matches!(
            action,
            SuperviseAction::Hold {
                why: "a later stage has already been dispatched",
                ..
            }
        ));
    }

    #[test]
    fn a_recorded_stage_handoff_still_guards_validation_after_the_chart_changes() {
        // `code` dispatched `review` into the shared worktree. If the chart
        // changes `code.next` to `verify` while review is running, the
        // recorded stage handoff must still prevent validation in that tree.
        let mut l = lane("code");
        l.validations = vec![green("nextest", OLD)];
        l.child_stages = vec!["review".into()];
        let mut p = chart();
        p.stages[0].next = Some("verify".into());
        p.stages.push(stage("verify", None));

        let action = plan(&[l], &p, &sup(), NOW).pop().unwrap();
        assert_eq!(action.token(), "hold", "{action:?}");
        assert!(matches!(
            action,
            SuperviseAction::Hold {
                why: "a later stage has already been dispatched",
                ..
            }
        ));
    }
}
