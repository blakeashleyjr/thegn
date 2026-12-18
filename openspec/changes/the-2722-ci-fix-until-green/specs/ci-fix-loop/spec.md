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
run only through `thegn job run` and its selected-runner admission and receipt
contracts.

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

### Requirement: A repair session is owned by the PR queue and bounded by durable budgets

A CI repair session SHALL use the existing PR-queue lease and agent-attempt
budget when exactly one live PR-queue row owns its worktree. With no live
PR-queue row, the durable repair-session ledger SHALL own a worktree-scoped
lease and attempt budget. Multiple live PR-queue rows or another live repair
owner MUST hold dispatch. A session MUST bind the CI run/job and provider
context when known, PR/worktree, head SHA, approved profile digest, and
redacted log evidence. Before dispatching a remote attempt, Thegn MUST durably
reserve one attempt and its maximum compute cost against configured
per-session limits.
Restart, duplicate failure events, or agent retries MUST NOT reset those
limits. A proven receipt settles its reservation to measured or provider
estimated cost; an ambiguous attempt retains its reservation until reconciled.
Stale evidence, unavailable cost bounds, exhausted budgets, or competing
ownership MUST hold the session without another dispatch.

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

#### Scenario: Multiple live PR rows make ownership ambiguous

- **WHEN** more than one live PR-queue row owns the failing worktree
- **THEN** no repair session dispatches an agent or runner attempt
- **AND** the CI view reports the competing rows for human resolution

#### Scenario: A failure loop reaches its attempt or spend cap

- **WHEN** another remote attempt would exceed the durable attempt limit or
  maximum compute spend
- **THEN** the session stops before dispatch and exposes a needs-human hold
- **AND** restarting or replaying the CI event does not restore the budget

#### Scenario: A runner outcome is indeterminate

- **WHEN** the runner cannot prove whether a dispatched attempt completed
- **THEN** the attempt remains charged against the attempt limit and its spend
  reservation remains committed until reconciliation
- **AND** Thegn does not dispatch the same attempt again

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

When configured, an agent review SHALL be bound to the exact candidate head and
diff. The merge queue MAY require its structured passing verdict as one of its
normal gates. A configured forge required check MAY be published only through
an explicit provider write capability bound to the exact repository, ref and
head. Review is off by default; unsupported or unavailable publication MUST be
reported as unavailable and MUST NOT be represented as a passing check. A
review verdict alone MUST NOT bypass CI or merge-queue gates.

#### Scenario: A required merge-queue review is missing or stale

- **WHEN** the merge queue requires agent review and no passing verdict exists
  for the candidate's current head and diff
- **THEN** the candidate is held and cannot land

#### Scenario: Required-check publication is unsupported

- **WHEN** a configured provider does not expose the required check write
  capability
- **THEN** no check is published and the review gate reports unavailable
- **AND** no successful check is fabricated
