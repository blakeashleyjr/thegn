# CI fix-until-green

## ADDED Requirements

### Requirement: A CI repair uses an approved typed workflow profile

Thegn SHALL turn supported CI workflow metadata into a versioned profile draft
that a user reviews and saves in trusted configuration before execution. The
profile MUST identify its source workflow/job and supported recipe fields,
report unsupported constructs, and bind each run to a profile digest. Raw CI
workflow YAML, third-party actions, repo-authored policy, secrets, and
unresolved expressions MUST NOT be executed or treated as authority to select
a runner, increase a limit, or provide credentials. An approved profile SHALL
run only through the authenticated repair admission path and its selected-runner
admission and receipt contracts. Before admission, Thegn MUST match the
approved profile's repository identity, workflow revision, workflow/job
identity, effective runner OS/architecture, and supported environment/setup
mapping to the particular failed job. A valid digest alone is insufficient.
An unsupported or unmapped effective environment is held for an explicit
supported mapping.

#### Scenario: A supported job is approved and reproduced remotely

- **WHEN** a user saves a supported workflow-derived profile and requests
  reproduction for a failed CI job
- **THEN** `thegn job run` executes the typed recipe on the explicitly selected
  Sprites or Vercel runner against a pinned worktree snapshot
- **AND** its receipt identifies the source snapshot and profile digests

#### Scenario: A profile contains an unsupported workflow feature

- **WHEN** a workflow draft contains an action, dynamic expression, secret,
  service, or other feature outside the supported recipe contract
- **THEN** the draft names the unresolved feature and execution is held until
  the user supplies a supported explicit mapping
- **AND** no workflow-authored shell or credential is dispatched

#### Scenario: An outdated or mismatched profile is held

- **WHEN** the approved profile names another repository, workflow revision,
  workflow/job identity, effective runner environment, or supported setup
  mapping than the failed job
- **THEN** admission is held with the mismatched identity field identified
- **AND** the profile cannot supply reproduction evidence for that job

#### Scenario: The failed job requires an unsupported environment mapping

- **WHEN** the failed job's effective environment includes an OS, architecture,
  or setup requirement without a supported explicit profile mapping
- **THEN** admission is held until the user approves a supported mapping
- **AND** no default or profile from another job is substituted

### Requirement: A repair session is owned by the PR queue and bounded by durable budgets

A CI repair session SHALL use the existing PR-queue lease and agent-attempt
budget when exactly one live PR-queue row owns its worktree, and the row MUST
meet the existing PR eligibility checks. A standalone worktree repair MAY use
a durable worktree-scoped lease only when there is no live PR-queue row and
trusted user configuration explicitly opts that worktree into standalone
repair; the opt-in is disabled by default. Multiple live PR-queue rows or
another live repair owner MUST hold dispatch. Both ownership paths MUST bind
the CI run/job, provider context, PR/worktree, head SHA, approved profile
digest, and redacted log evidence. Provider host, project, repository and
authenticated account principal MUST be known and match the run and fresh
cache context; only the provider run-attempt identifier may be unknown. Before
each paid remote dispatch, an authenticated, lease-bound host admission MUST
durably reserve one attempt and its maximum compute cost against both session
and repository/head aggregate limits. Restart, duplicate events, different
jobs/runs/profiles on the same head, or agent retries MUST NOT reset aggregate
limits. Provider-ledger setup, transfer, execution and cleanup commitments
remain reserved until authoritative settlement, including paid setup before a
recipe starts and successful exit with pending cleanup. Stale evidence,
unavailable cost bounds, exhausted budgets, or competing ownership MUST hold
the session without another dispatch.

`off` (the default) MUST record no repair candidate or dispatch. `suggest`
MUST present an actionable notification and require a human action before
revalidation and admission for either ownership path. `auto` MAY dispatch the
eligible PR-owned path, or the standalone path only with the trusted opt-in.
Failure logs and worker-controlled data MUST NOT grant opt-in, submission
authority, budget, credentials or profile selection. The legacy PR failure
handoff retains its existing push behavior; fix-until-green uses a distinct
repair task that cannot push or mutate the forge. The host MUST enforce this
at the worker process boundary by withholding forge credentials, removing
inherited git credential helpers, denying worker network access to the forge,
and blocking push-capable git operations; repair admission is available only
through narrow authenticated host IPC. Repair-owned edits/commits may advance
the pinned source snapshot under the exclusive lease and consume the same
per-head budget. Verified repair-owned descendant snapshots remain aliased to
the initial failed-job head's aggregate budget; unrelated head/tree changes
invalidate the session.

Within the repair worker context, every submission route—including ordinary
`thegn job run`, recipes and the cargo shim—MUST be mediated by repair
admission or refused; it MUST NOT fall through to normal submission, create a
second reservation or choose another profile. Normal non-repair job submission
remains available under its existing policy.

An explicit trusted budget-renewal operation MAY add a configured bounded
tranche after showing settled spend and unresolved provider commitments. It
MUST be audited and MUST preserve all prior accounting; no run, job, profile,
restart or event replay implicitly renews a head budget.

#### Scenario: A bounded attempt passes

- **WHEN** an admitted agent repairs a pinned failure and the approved profile
  exits successfully on the selected runner
- **THEN** the session records a passed reproduction against that snapshot
- **AND** no forge workflow is reported as passed and no commit is pushed

#### Scenario: A standalone worktree failure is repaired without a PR row

- **WHEN** an opted-in worktree has a failed CI run and no live PR-queue row
  owns it
- **THEN** the durable repair-session ledger owns one worktree-scoped lease
  and bounded attempt/spend budget
- **AND** duplicate events or another live session cannot dispatch a second
  fixer

#### Scenario: Default-off blocks both ownership paths

- **WHEN** `mode = "off"` for a failed run owned by either one eligible PR row
  or an opted-in standalone worktree
- **THEN** no repair candidate is recorded, no lease is claimed, and no agent
  or runner dispatch occurs

#### Scenario: Suggest mode requires a human action for both ownership paths

- **WHEN** `mode = "suggest"` and the failed run belongs to either one
  eligible PR row or an opted-in standalone worktree
- **THEN** an actionable notification is shown without dispatch
- **AND** a human action revalidates current ownership, head, provider context,
  profile and cached log before claiming a lease

#### Scenario: Unknown or mismatched provider context holds both paths

- **WHEN** the provider context for a PR-owned or standalone failure is
  unknown or differs from the run/cache context
- **THEN** automatic and human-authorized dispatch are held without spending
  budget
- **AND** an unknown provider run-attempt identifier alone is allowed when
  every other provider-context field is known and matching

#### Scenario: Multiple live PR rows make ownership ambiguous

- **WHEN** more than one live PR-queue row owns the failing worktree
- **THEN** no repair session dispatches an agent or runner attempt
- **AND** the CI view reports the competing rows for human resolution

#### Scenario: A failure loop reaches its attempt or spend cap

- **WHEN** another remote attempt would exceed the durable attempt limit or
  maximum compute spend
- **THEN** the session stops before dispatch and exposes a needs-human hold
- **AND** restarting or replaying the CI event does not restore the budget

#### Scenario: Different session identities share the per-head budget

- **WHEN** sequential failed jobs, a rerun with a different run identifier,
  or a newly approved profile start on a head whose aggregate budget is
  exhausted
- **THEN** each new session is held before dispatch
- **AND** only an explicit audited trusted renewal can add a bounded tranche

#### Scenario: Repair-owned source changes advance within the same budget

- **WHEN** a repair agent changes source and commits under its current lease,
  then requests another verification attempt
- **THEN** Thegn verifies and pins the new source snapshot as the next attempt
- **AND** the attempt consumes the existing per-head budget and no push or
  forge mutation occurs

#### Scenario: Parallel, stale-lease, and alternate-path submissions are held

- **WHEN** parallel repair requests race, the lease is stale/lost, or the agent
  invokes an ordinary recipe or cargo shim instead of authenticated repair
  admission
- **THEN** at most one valid lease-bound reservation is created, stale/lost
  requests are refused, and alternate paths cannot dispatch or choose a profile
- **AND** the repair worker cannot fall through to normal submission while
  ordinary non-repair job submission remains available under its existing policy

#### Scenario: A runner outcome is indeterminate

- **WHEN** the runner cannot prove whether a dispatched attempt completed
- **THEN** the attempt remains charged against the attempt limit and its spend
  reservation remains committed until reconciliation
- **AND** Thegn does not dispatch the same attempt again

#### Scenario: Paid setup fails before the recipe starts

- **WHEN** runner setup or upload has incurred provider cost but the recipe is
  refused before start
- **THEN** the attempt and maximum commitment remain in the outer ledger until
  authoritative provider pricing and cleanup are confirmed

#### Scenario: Successful exit has pending cleanup

- **WHEN** the recipe exits successfully but provider sandbox deletion is
  pending or unconfirmed
- **THEN** the full reservation remains committed in the aggregate and session
  budgets until provider-ledger reconciliation confirms cleanup and settlement

### Requirement: CI repair progress is projected in the right-panel CI view

The right-panel CI view SHALL expose repair actions and durable session state,
including approval, reproduction, agent work, verification, pass, budget hold,
and needs-human outcomes. It SHALL bind displayed evidence to the PR head and
profile digest and show bounded receipts and cumulative runner cost. Rendering
or refreshing this state MUST NOT start work or add provider I/O to the host
event loop.

#### Scenario: A repair is running or held

- **WHEN** a repair session changes state
- **THEN** the CI view presents its current phase, attempt usage, pinned
  evidence, cost and any hold reason from durable state
- **AND** refreshing the panel does not dispatch an agent or runner job

### Requirement: Agent review is an optional authoritative gate

When configured, a read-only candidate review SHALL be scheduled for each
current eligible candidate whether CI was initially green or became green
after repair. It MUST be bound to the exact candidate head and diff, with
trusted task-run verdict provenance, and revalidated before it satisfies a
gate. A changed candidate head or diff invalidates the verdict. The merge queue
MAY require its structured passing verdict as one of its normal gates. A
configured forge required check MAY be published only through an explicit
provider write capability bound to the exact repository, ref and head. Review
is off by default; unsupported or unavailable publication MUST be reported as
unavailable and MUST NOT be represented as a passing check. A review verdict
alone MUST NOT bypass CI or merge-queue gates.

#### Scenario: A required merge-queue review is missing or stale

- **WHEN** the merge queue requires agent review and no passing verdict exists
  for the candidate's current head and diff
- **THEN** the candidate is held and cannot land

#### Scenario: An initially green eligible candidate receives a review

- **WHEN** review is configured as a required gate and an eligible candidate's
  CI is already green without a repair session
- **THEN** the read-only candidate review is scheduled and the candidate waits
  for its trusted passing verdict before landing

#### Scenario: Candidate changes invalidate review evidence

- **WHEN** the candidate head or diff changes after review completes
- **THEN** the old verdict no longer satisfies the gate
- **AND** review is scheduled for the new current candidate before landing

#### Scenario: Required-check publication is unsupported

- **WHEN** a configured provider does not expose the required check write
  capability
- **THEN** no check is published and the review gate reports unavailable
- **AND** no successful check is fabricated
