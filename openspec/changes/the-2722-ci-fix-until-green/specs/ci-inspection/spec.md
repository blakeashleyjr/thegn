## MODIFIED Requirements

### Requirement: A failed run can be handed to the headless agent engine under an explicit policy

thegn SHALL support handing a failed CI run to the shared agent-task engine as
a `pr_ci_failure` task (prompt variables: branch, worktree, workflow, run id
and URL, job name, and a redacted log excerpt centered on the first failure
line), governed by `[ci.autofix] mode = "off" | "suggest" | "auto"` (default
`off`). The legacy PR-queue handoff remains owned by the PR queue and retains
its existing prompt and push behavior. A fix-until-green repair uses a distinct
no-push repair-mode task and authenticated repair admission path.

For a PR-owned failure, dispatch MUST occur only through exactly one live
PR-queue row for the failing worktree (merged and closed rows for the same
checkout are history; two or more live rows hold the handoff with a
notification naming them). The PR MUST be open, the PR queue enabled with an
agent configured, the row not settled, merging or already running an agent,
the run head equal to the PR's current head and worktree HEAD, and the
`agent_max_attempts` budget available. Every refusal raises or updates a single
notification for the candidate and spends nothing, except that a duplicate
claim exits silently and a cached-context mismatch leaves an existing
candidate notification unchanged. Candidate identity includes the worktree,
run, job, head SHA, provider attempt when known, and known provider context.
Each admitted run spends exactly one attempt of the row's budget (shared with
the PR queue's own agent runs) under the row's PR-agent lease, and a candidate
with the same identity is never dispatched twice.

Without a live PR-queue row, a repair-mode handoff MAY be eligible only when
trusted user-owned configuration explicitly opts that worktree into standalone
repair; this opt-in is disabled by default. The durable repair-session ledger
then owns a worktree-scoped lease. It MUST refuse standalone dispatch if any
live PR-queue row owns the worktree, if multiple live rows are found, or if
another repair lease is active. Workflow data, task/log content and
worker-controlled environment MUST NOT set this opt-in.

For both ownership paths, the provider context captured with the failed run
and cached log MUST be known and match the current context before any
automatic or human-authorized dispatch. Context includes provider host,
project/repository and authenticated account principal; credentials are never
part of its identity. The provider run-attempt identifier may be unknown, but
if known it MUST match. The prompt excerpt MUST come from the redacted cache,
never a fresh fetch, and the shell MUST remain fully functional with no agent
configured.

In `off` mode, no candidate is recorded and no handoff or repair lease is
claimed. In `suggest` mode, an actionable notification and fix action require a
human keypress; the action revalidates ownership, PR eligibility, head,
provider context, profile and cached evidence before admission. In `auto`
mode, the PR path follows the existing eligibility rules and standalone
repair is permitted only with its trusted opt-in. Cache freshness and provider
context checks apply equally to automatic and human-authorized dispatch.

#### Scenario: Suggest mode waits for the human on an eligible PR handoff

- **WHEN** `mode = "suggest"` and a run fails for a worktree's current branch
- **AND** exactly one eligible PR-queue row and usable current cached log
  evidence exist
- **THEN** a notification and a fix action appear, and no agent runs until
  the user invokes the action

#### Scenario: Suggest mode waits for the human on an opted-in standalone handoff

- **WHEN** `mode = "suggest"`, there is no live PR-queue row, and trusted
  configuration opts the worktree into standalone repair
- **AND** usable current cached log evidence exists
- **THEN** a notification and a fix action appear, and no agent runs until
  the user invokes the action

#### Scenario: Default-off blocks an eligible PR handoff

- **WHEN** `mode = "off"` and a failed run belongs to an otherwise eligible
  PR-queue row
- **THEN** no candidate is recorded, no lease is claimed, and no agent runs

#### Scenario: Default-off blocks standalone repair

- **WHEN** `mode = "off"` and a failed run has no live PR-queue row, even if
  trusted standalone opt-in is configured
- **THEN** no candidate is recorded, no lease is claimed, and no agent runs

#### Scenario: PR handoff holds when provider context is unknown or mismatched

- **WHEN** an otherwise eligible PR failure has unknown provider host, project,
  repository or authenticated principal, or current context differs from the
  cached run/log context
- **THEN** automatic and human-authorized dispatch are held without spending
  an attempt
- **AND** an unknown run-attempt identifier alone is allowed when all other
  context fields are known and matching

#### Scenario: Standalone handoff holds when provider context is unknown or mismatched

- **WHEN** an opted-in standalone failure has unknown provider host, project,
  repository or authenticated principal, or current context differs from the
  cached run/log context
- **THEN** automatic and human-authorized dispatch are held without spending
  an attempt
- **AND** an unknown run-attempt identifier alone is allowed when all other
  context fields are known and matching

#### Scenario: Authorizing a suggestion whose cached log is gone

- **WHEN** the user invokes a suggested fix after its cached log was dropped
  or replaced (retention, a re-run attempt, or a provider-context purge)
- **THEN** no candidate is claimed, no attempt is spent, no agent runs, and a
  `needs_human` notification reports that the evidence is no longer current,
  the stale evidence-ready action is retired, and the status line reports the
  hold; in mode `off` nothing is recorded

#### Scenario: Authorizing a suggestion when the state database fails

- **WHEN** reading the cached log fails and the hold notification cannot be
  written
- **THEN** no candidate is claimed, no attempt is spent, and no agent runs;
  the action reports the cache-read and notification-write failures in the
  status line without relying on SQLite

#### Scenario: A failure without PR ownership only notifies without opt-in

- **WHEN** `mode = "auto"` and a run fails for a worktree with no PR-queue row
  and no trusted standalone opt-in
- **THEN** no agent is dispatched and a `ci_run_failed` notification lists
  the run's failed jobs

#### Scenario: Auto mode refuses a stale PR head

- **WHEN** `mode = "auto"` and a run fails whose head SHA is not the PR's
  current head or the worktree's HEAD
- **THEN** no agent is dispatched, no attempt is spent, and the candidate's
  notification says autofix is held

#### Scenario: The PR-queue attempt budget bounds retries

- **WHEN** the worktree's PR-queue row has already consumed its
  `agent_max_attempts`
- **THEN** further failures only notify that the PR-queue agent budget is
  exhausted, and no agent is dispatched
