# Selected runner routing

## ADDED Requirements

### Requirement: Typed recipes require explicit runner and source identity

The Job contract SHALL accept only allowlisted typed build/test/lint recipes for
selected-runner submissions. A selected recipe MUST name its runner explicitly,
pin the captured source digest, and omit arbitrary command steps. The route MUST
forward the spec deadline to the runner. A recipe spec MUST leave every field
the route cannot forward at its default; submission MUST fail otherwise instead
of silently ignoring a value. The route MUST resolve only that configured runner
and MUST refuse when it is unavailable or when the captured source identity
differs. It MUST NOT choose a runner from interactive worktree placement or fall
back to local execution.

#### Scenario: Selected recipe reaches configured runner

- **WHEN** a valid typed recipe names an available runner, its pinned source
  matches the captured source, and its timeout is set
- **THEN** the route submits the recipe, source identity and deadline to that
  runner

#### Scenario: A field the route cannot forward is set

- **WHEN** a recipe spec sets env, secrets, services, caches, shards, resources,
  isolation, placement, artifacts, results, retry, or source.exclude
- **THEN** validation fails before any runner call and names the field

#### Scenario: Missing runner or mismatched source

- **WHEN** the named runner is unavailable or the captured digest differs
- **THEN** the route returns a typed refusal before submission

### Requirement: Explicit CLI submission from a configured runner

`thegn job run` SHALL submit one allowlisted recipe (`cargo-build`,
`cargo-test`, `cargo-clippy` or `cargo-nextest`) to exactly one runner, named
by `--runner` or else by `[jobs] runner`, which MUST be an `[env.<name>]` whose
provider is `sprites` or `vercel`, or whose placement is `ssh`. The command
MUST pin the digest of the source the executor verifies, MUST NOT accept a
free-form command, and MUST NOT choose another runner when the named one cannot
be built. Sprites and Vercel runners MUST be built from the env's own provider
configuration; the provider token MUST stay on the submitting host and MUST
NOT enter the recipe's environment. An SSH job MUST use the submitting
worktree's immutable `HEAD` commit as its source and the effective SSH host
configuration owned by the host running the command.
A missing token, project binding or supported provider MUST fail before any
snapshot is sent and name what is missing. The command MUST refuse to run when
`THEGN_SELECTED_JOB` is set, which the executors set in the recipe environment.
An interrupt SHALL cancel the job through the route's cancel handle. The
process SHALL exit with the recipe's exit code, `130` for a cancel, `124` for a
deadline, `128 + n` for signal `n`, and `1` when no outcome was proven.

#### Scenario: Runner cannot be built

- **WHEN** the selected env has no resolvable token, no bound Sprite or Vercel
  team and project, no usable SSH target, or an unsupported provider
- **THEN** the command fails with an error naming the env and the missing
  setting, and nothing is submitted

#### Scenario: Started inside a selected job

- **WHEN** `thegn job run` runs with `THEGN_SELECTED_JOB` set
- **THEN** it refuses before any runner is built, any token is resolved or any snapshot is taken

### Requirement: A lost SSH job stays resumable

When contact with an SSH builder is lost, at launch or while following, the
runner MUST NOT stop the job. The receipt SHALL be indeterminate and SHALL name
`thegn job attach <attempt-id>`. That command SHALL resume the persisted attempt
from the builder's run files, or return the outcome already recorded, and MUST
NOT submit anything. No receipt SHALL promise a recovery that no command
performs.

#### Scenario: Attach after contact returns

- **WHEN** polls fail for longer than the lost-contact limit, contact returns
  and the operator runs `thegn job attach` with the receipt's attempt ID
- **THEN** the command reports the job's real exit code and log tail

The runner SHALL record why it stops a job before asking the builder to. The
builder's cancel marker alone MUST NOT be reported as a cancellation.

#### Scenario: Attach after a job died

- **WHEN** a job ended without an exit status and the operator attaches twice
- **THEN** both receipts are indeterminate

#### Scenario: Attach after a lost deadline stop

- **WHEN** the deadline stop took effect but its reply was lost
- **THEN** attaching reports the job as timed out

### Requirement: Results identify the submitted operation

The route MUST validate returned runner, recipe and source identity. A successful
exit, nonzero exit, cancellation, deadline timeout and signal termination SHALL
read back through the existing `JobResult` shape as succeeded, failed,
cancelled, timed out and failed respectively. A receipt whose `attempt_id` is
present MUST be nonblank with no control characters, and an indeterminate
receipt MUST carry an attempt identity; a receipt with a missing or malformed
identity SHALL be treated as unproven. A refusal raised before the runner call
SHALL read back as rejected. A runner call that yields no trustworthy terminal
receipt — a transport failure, an unproven completion, or a mismatched
receipt — SHALL read back as indeterminate, never as rejected, because the
recipe may already have run. An indeterminate receipt whose attempt ID is
absent or blank SHALL become `SelectedFailure::Unproven` with the indeterminate
refusal, while an indeterminate receipt carrying a usable attempt identity
SHALL be preserved so recovery can inspect the original execution. The
retained log tail SHALL be bounded and SHALL report truncation when earlier
output is discarded. Provider qualification and stock interactive command
interception are outside this contract.

#### Scenario: Indeterminate receipt has no usable attempt identity

- **WHEN** a runner returns an indeterminate completion with no attempt ID or
  with an empty or whitespace-only attempt ID
- **THEN** the route becomes `SelectedFailure::Unproven`, while a receipt with a
  usable identity is preserved

#### Scenario: Runner cannot prove completion

- **WHEN** the runner call fails after submission, a runner returns no terminal
  exit code, or a receipt carries a missing, blank, whitespace-only or
  control-bearing attempt identity
- **THEN** the result is reported as indeterminate rather than rejected or
  succeeded

#### Scenario: Selected recipe is read back through JobResult

- **WHEN** a project-selected allowlisted recipe returns exit code zero, a
  nonzero code, cancellation, a deadline timeout or a signal
- **THEN** the user-facing result is respectively `Succeeded`, `Failed`,
  `Cancelled`, `TimedOut` or `Failed`, preserving the bounded log tail

#### Scenario: Selected route is unavailable

- **WHEN** a project-selected recipe names a runner that is not available
- **THEN** the user-facing result is `Rejected`, with no placement-derived
  fallback or fabricated provider/run metadata

#### Scenario: Output exceeds the retained tail

- **WHEN** the runner returns more than 16 KiB of output
- **THEN** only the tail is retained and the result reports
  `truncated.logTail`

### Requirement: Per-project runner binding and route inspector

The selected runner SHALL be resolvable per project. A trusted
`[project.<slug>.jobs] runner` (legacy `[workspace.<slug>.jobs]`) SHALL win over
the global `[jobs] runner` for that project only, and the global key SHALL
remain the fallback. A repo-root `.thegn.*` overlay MUST NOT set it, and an
ambiguous or refused project block MUST fail closed (no runner, not the global
one). An explicit `--runner` SHALL win over both; a blank or whitespace-only
`--runner` SHALL count as no flag. `thegn job route [--json]`
SHALL print the effective destination and the reason (project binding, global
default, or local) without resolving a token or dispatching anything.

#### Scenario: Two projects bind different runners

- **WHEN** project A binds `[project.a.jobs] runner = "sp"` and project B has
  no binding while `[jobs] runner = "vx"`
- **THEN** `job route` reports `sp` with source `project` for A and `vx` with
  source `global` for B

#### Scenario: Nothing selects a runner

- **WHEN** neither a project binding nor `[jobs] runner` is set
- **THEN** `job route` reports destination `local` and `job run` still
  requires `--runner`

#### Scenario: A refused project block fails closed

- **WHEN** a project's trusted block is ambiguous or refused while `[jobs]
runner` is set and the operator passes no `--runner` (or only a blank one)
- **THEN** `job run` stops with the refusal reason and does not use the global
  `[jobs] runner`, while an explicit non-blank `--runner <env>` still selects
  that env

#### Scenario: A blank --runner does not override a project binding

- **WHEN** a project binds `[project.a.jobs] runner = "sp"` and the operator
  passes `--runner ""` or `--runner "  "`
- **THEN** `job run` selects the project binding `sp` instead of treating the
  blank flag as an override or falling back to `[jobs] runner`

#### Scenario: SSH submission uses the committed run source

- **WHEN** an agent submits `thegn job run --runner builder cargo-nextest` from
  a worktree with a committed `HEAD` and additional dirty files
- **THEN** the host-side SSH runner stages only the claimed commit, validates
  the selected runner, source and recipe identities, and returns the
  bounded result without SSH credentials in the agent environment

### Requirement: Automatic route for a stock terminal agent

A project that sets the trusted `[project.<slug>.jobs] route = "auto"` and has
an effective runner SHALL route its terminal agent's qualified build and test
recipes through the same request as `thegn job run`. A recipe is qualified
only when it is exactly `cargo build` or `cargo test` with no further
arguments, run at the worktree root with no build-altering environment.
Compound (`a && b`) and piped
(`a | b`, producer side only) lines SHALL be judged command by command; any
shell syntax the matcher does not model SHALL be reported as outside coverage.
Everything else SHALL run the real tool unchanged. `route` SHALL have no global
spelling and SHALL default to off. A qualified recipe that cannot reach its
runner SHALL fail with the reason and MUST NOT start a local compiler; running
locally SHALL require an explicit `THEGN_JOB_LOCAL=1`, announced on stderr. The
shim MUST pass through inside a selected job.

#### Scenario: Only the opted-in project routes

- **WHEN** project A sets `route = "auto"` and project B does not, both with a
  runner
- **THEN** `cargo build` at A's root routes remotely and at B's root runs
  locally

#### Scenario: A near-miss stays local and says so

- **WHEN** the agent runs `cargo build --release`
- **THEN** the real `cargo` runs and a notice states that the closed recipe
  forwards no arguments

#### Scenario: A routed recipe cannot reach its runner

- **WHEN** the runner refuses, is unavailable or its acknowledgement is lost
- **THEN** the command exits non-zero with the reason and no local build runs
