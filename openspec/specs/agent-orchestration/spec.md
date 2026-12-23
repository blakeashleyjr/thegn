# agent-orchestration Specification

## Purpose

TBD - created by archiving change harden-pipeline-slot-accounting. Update Purpose after archive.

## Requirements

### Requirement: Workflow configuration is format-neutral and preserves legacy pipeline charts

The core configuration SHALL expose typed `[workflow]` and
`[workflows.<name>]` values that deserialize through TOML, YAML, and JSON using
the same serde schema. `Step`, `Transition`, and `Condition` SHALL reject
unknown fields. A step's `next` SHALL accept either one destination name or an
ordered list of `{ if, goto }` transitions. Legacy `[[pipeline.stages]]`
configuration SHALL be projected into the reserved in-memory `pipeline`
workflow, and user configuration SHALL NOT define `[workflows.pipeline]`.
When no legacy stages exist, the reserved chart SHALL contain only the
implement → review → gate → land path. Workflow kinds SHALL be `implement`,
`review`, `docs`, `agent`, `gate`, `approval`, `lead_decision`, and `land`, with
`custom` retained as an alias for `agent`. Steps SHALL support role, prompt,
user-defined verdicts, block policy, failover, task and dependency fields.

#### Scenario: Legacy stages appear in the reserved workflow chart

- **WHEN** a configuration contains `[[pipeline.stages]]` and no named
  `pipeline` workflow
- **THEN** each legacy stage appears in order in the in-memory `pipeline`
  workflow with its agent, prompt, validation tasks, requirements and next edge
  preserved

#### Scenario: User-defined reserved chart is rejected

- **WHEN** a configuration defines `[workflows.pipeline]`
- **THEN** workflow validation reports that `pipeline` is reserved

#### Scenario: Shipped default remains minimal

- **WHEN** no legacy pipeline stages are configured
- **THEN** the reserved chart contains implement, review, gate and land in that
  order, with each step transitioning to the next and land terminal

### Requirement: MCP can launch and durably track one configured agent

thegn SHALL expose a write-scoped `agent.dispatch` MCP action that accepts a
configured agent, an existing worktree, a non-empty task, and a real dispatch
identity. It SHALL run the offline admission checks of `thegn agent run --track` (dispatch
identity, stage and task) and its plain-open tracking path, without worktree
agent binding or the CLI preflight, and SHALL leave harness command construction,
model selection, environment composition, credentials, resource caps and
sandbox selection to trusted configuration and the daemon launch path. It MUST
NOT accept raw argv or caller environment, and MUST use the caller-supplied
issue identity rather than inventing an authority id. It MUST validate the
identity's canonical syntax and require an absolute worktree path before
launch, and MUST NOT be offered or run over a scoped control token (the Lead). A
configured stage MAY supply the agent's model, environment and permission
policy. A successful response SHALL include `status`, `final_message`, and
`duration_ms`; when the action only starts a worker, status MUST say `running`
and final_message MUST be null. The MCP audit event for the call MUST NOT carry
the task text: it MUST use the same length-and-digest marker as the other
free-text arguments, while the identifying fields survive unchanged.

After dispatch admission, the canonical issue and worktree identity MUST be
carried through environment pinning, launch preparation, and roster tracking;
the launch path MUST NOT resolve an admitted alias independently. When a
pipeline stage overrides an agent's harness, the effective harness MUST also
select native session id handling, resume and fork commands, harness-specific
arguments, and the retained daemon fork recipe.

The same launch capability SHALL also be exposed as `agents.run`, with the
same write scope, arguments, admission checks, durable row, and response shape.
This spelling gives orchestrators an explicit run tool alongside the existing
`agent.dispatch` name.

`agents.run` SHALL apply the same environment selection as `thegn agent run`:
an explicit `exec_env` must be configured and owner-allowlisted; otherwise an
unbound worktree is pinned to `pipeline` when that environment exists.

#### Scenario: A write-scoped MCP caller dispatches a configured worker

- **WHEN** a caller with write scope supplies a configured agent, an existing
  isolated worktree, a valid issue identity and a non-empty prompt
- **THEN** the daemon launches through native sandbox/environment composition,
  the session is associated with a durable running dispatch row, and the MCP
  response identifies the session and dispatch row

#### Scenario: Read-only MCP scope cannot launch a worker

- **WHEN** a caller without write scope invokes `agent.dispatch`
- **THEN** scope admission rejects the call before any session or roster row is
  created

#### Scenario: Native launch names stay inside the agent namespace

- **WHEN** native open or fork receives a configured `[[tools]]` name, an
  unknown name, a name present in both agent and tool registries, or a
  registered harness without a headless form
- **THEN** admission refuses before spawning; a configured `[[agents]]` name or
  a registered headless harness may proceed through effective command
  selection

#### Scenario: A confined native launch has a daemon-owned roster binding

- **WHEN** a Lead-confined native agent launch is resolved
- **THEN** its dispatch-row identity names a durable row that owns the
  requested agent and worktree; a stored automation rule must match the Lead
  origin, while an initial queued stage row may carry its triggering event as
  the origin before the rule is recorded; otherwise the launch is refused
  before resolution or spawn

#### Scenario: A Lead-confined dispatch cannot set the worktree agent binding

- **WHEN** a Lead-confined `sessions.open` request asks to bind its agent name
  to a worktree
- **THEN** the daemon refuses before launch resolution and preserves any
  existing daemon-owned worktree agent binding

#### Scenario: A Lead-confined open cannot resume a harness session

- **WHEN** a Lead-confined `sessions.open` request sets `agent.resume` or
  `agent.continue_last`
- **THEN** the transport and the daemon's own re-check refuse it naming the
  field, as they refuse `agent.fork`, before any launch resolution or spawn

#### Scenario: A Lead-confined open cannot add per-launch permissions

- **WHEN** a Lead-confined `sessions.open` request sets a non-empty
  `agent.permissions` list
- **THEN** the transport and the daemon's own re-check refuse it naming
  `permissions`, before any launch resolution or spawn

#### Scenario: Malformed dispatch identity is refused before launch

- **WHEN** a caller supplies a malformed issue identity
- **THEN** local dispatch identity admission refuses before the daemon launch

#### Scenario: Dispatch aliases retain their admitted canonical identity

- **WHEN** a write-scoped caller dispatches through a symlink worktree alias
  and a normalized issue spelling
- **THEN** environment selection, launch, and the durable row use the
  canonical worktree and issue identity admitted before daemon contact

#### Scenario: A stage harness override controls native launch identity

- **WHEN** a stage overrides its configured agent's harness
- **THEN** command rendering, native session id handling, resume/fork
  selection, and the retained fork recipe use that effective stage harness

#### Scenario: A tracked launch whose roster write fails is cleaned up

- **WHEN** the agent session opens but durable dispatch tracking cannot be
  recorded
- **THEN** the launch path attempts to kill the session and returns the
  tracking failure rather than reporting success

#### Scenario: The audit trail never carries the dispatch task text

- **WHEN** a write-scoped caller invokes `agent.dispatch` with a task
- **THEN** the MCP audit event records the task as a length-and-digest marker,
  never its text, while `agent`, `worktree`, `issue_id` and `stage` are logged
  unchanged

### Requirement: MCP env selection is owner-allowlisted

When `agent.dispatch` receives `exec_env`, the MCP server SHALL require that
the name identify a configured `[env.<name>]` and appear in the owner's
`[mcp.serve] allowed_envs` list, then pin that env to the worktree before
launch. An empty `allowed_envs` list SHALL allow no explicit env selection.

#### Scenario: Allowed env is selected for dispatch

- **WHEN** a write-scoped caller supplies an `exec_env` present in both
  `[env.<name>]` and `[mcp.serve] allowed_envs`
- **THEN** the worktree is pinned to that env before the daemon launches the
  session

#### Scenario: Disallowed env is refused

- **WHEN** a caller supplies an env absent from the owner allow list
- **THEN** MCP returns a clear refusal before daemon contact or launch

### Requirement: A roster row distinguishes a live worker from an exited one

thegn SHALL record a dispatch row's worker exit — the exit code when it was
reaped, and when the exit was observed — and SHALL derive from it a liveness
that separates a row whose worker is still running from a row whose worker has
finished but which no supervisor has closed. Absence of an exit stamp MUST mean
_unknown_, never _exited_: a row from before the column existed, or one whose
hosting daemon is not recorded, MUST NOT be reported as finished. A row
whose worker has exited MUST still count as occupying its stage slot until a
supervisor closes it — exiting is not the same as being reconciled.

#### Scenario: An exited-but-unclosed row is not free capacity

- **WHEN** a worker exits and its row keeps a non-terminal status because
  closing it is the supervisor's verified decision
- **THEN** the row reports as exited-unverified rather than as a live worker,
  it still occupies its stage slot, and the operator-facing listing says so
  rather than showing a bare `running`

#### Scenario: A row with no exit stamp is treated as live

- **WHEN** a roster row predates the exit columns, or no daemon epoch is
  recorded on its run
- **THEN** the row reports as live, so nothing closes work that may still be
  running

#### Scenario: A daemon restart stamps the runs the old daemon hosted

- **GIVEN** a daemon records its per-boot epoch on every run it binds or
  relaunches, including the initial publication of a `session open --track`
  reservation
- **WHEN** a later daemon starts, or runs a reap pass, and an active run
  without an exit stamp carries an epoch that is neither its own nor that of
  another registered running daemon, and the run's session is not live
- **THEN** it stamps the exit time without an exit code, fenced on the
  observed run, status and epoch, before the stage executor's start-up
  reconcile
- **AND** a slot-holding row is noted `daemon restarted; worker lost`, a parked
  row keeps its note, and the row's status is left to the reap classification

#### Scenario: A live session is never treated as lost

- **WHEN** the run's session is live, its epoch belongs to a registered daemon
  whose process is still alive, or it is hosted by a UI process that registers
  no daemon
- **THEN** the run is not stamped

#### Scenario: An unobservable handoff stays active for retry

- **WHEN** a worker has a durable exit stamp but an artifact-specific Git
  probe fails, or HEAD/artifact observations change while the reap facts are
  collected
- **THEN** `dispatch reap --apply` leaves the row active and periodic daemon
  reconciliation does not park it; both may fail or park the row only after a
  stable observation confirms that the artifact is absent, untracked, or
  modified relative to HEAD
- **AND** the row continues occupying its stage slot until a later reap pass
  can establish the artifact state or a supervisor reconciles it

#### Scenario: A daemon-parked worker can be closed after a host restart

- **GIVEN** the daemon reaper parked a dispatch in `waiting_human` with its
  `reaped (daemon):` note
- **WHEN** `thegn dispatch reap --apply` can reach the daemon and the recorded
  session is absent from its live-session snapshot
- **THEN** the CLI marks the row `failed` and records why in its note
- **AND** ordinary human-parked rows, live sessions, and unavailable liveness
  remain unchanged
- **AND** the park reason is taken from the latest dispatch note and apply is
  fenced on the observed run and that note, so an older park cannot close a
  replacement run

#### Scenario: A park outside automatic reap policy names manual recovery

- **WHEN** a duplicate tracking attempt is blocked by an active row that reap
  cannot safely close, such as an unknown worker exit or a stale spawning row
  without a session id
- **THEN** the refusal names `thegn dispatch set-status <id> abandoned --why
'worker session is gone'` for an operator who has confirmed the session is
  gone

### Requirement: Creating a dispatch is one atomic, checkable step

thegn SHALL offer a claim operation that decides whether a dispatch may be
created and creates it inside a single transaction, so that the decision and
the insert cannot be interleaved with another claimant. The claim MUST refuse
when an equivalent row already occupies a slot, and MUST refuse when the
stage's configured concurrency is already fully occupied. Occupancy MUST be
counted from roster rows — including exited-but-unclosed ones — never from live
process or session liveness alone.

Equivalence MUST be keyed on the issue, the stage, the worktree AND the handoff
artifact, so that several workers of one stage running in one worktree on
different artifacts are recognised as distinct work rather than duplicates.
When either claim lacks an assigned artifact, the chunk path MAY distinguish
provisional work and MUST match a retry to the same chunk even if the existing
row has since been assigned its row-derived artifact. When both claims carry an
artifact, it MUST dominate the chunk path so different chunk descriptions
cannot concurrently own the same handoff.

A deliberate duplicate MUST remain possible through an explicit override that
requires a reason, and that reason MUST be recorded on the created row in the
same transaction, so an authorized duplicate is always distinguishable from a
runaway one. This override MUST NOT bypass the configured concurrency budget.
The public claim command MUST refuse a stage absent from the loaded pipeline
instead of treating it as unbounded.

Every pipeline helper that creates a new worker, including a finisher created
by `session open --resume-work`, MUST use the same atomic admission policy. A
spawning or running source with no exit stamp MUST NOT be resumed because its
worker may still be live. An eligible queued, parked, or positively exited
source SHALL be deliberately reconciled before its finisher competes for the
freed slot. Reconciliation and admission MUST commit together: a duplicate or
capacity refusal rolls the source back unchanged, and a concurrent supervisor
verdict MUST be preserved. The finisher's rendered prompt MUST bind its own
row id and row-derived artifact (with the source artifact only as parent/recovery
context), so the path the worker is told to commit is the path its roster row
publishes and the completion gate verifies.
Recovery evidence given to a finisher MUST be carried as bounded,
provenance-tagged data that cannot terminate its container, and prior terminal
output MUST NOT be replayed into the finisher prompt.

#### Scenario: Parallel chunks are not duplicates

- **WHEN** a supervisor claims a third coder in a worktree that already has two
  open coder rows, each producing a different chunk artifact
- **THEN** the claim is granted, because identity includes the artifact

#### Scenario: Simultaneous claimants receive one authoritative answer

- **WHEN** two independent database connections claim the final stage slot at
  the same time, or claim the same artifact while more than one slot is free
- **THEN** exactly one row is created, and the other claimant is refused as at
  capacity or as a duplicate based on the winner committed in the transaction

#### Scenario: Duplicate override preserves the stage budget

- **WHEN** a supervisor supplies a non-empty duplicate override while the
  stage is already at capacity
- **THEN** the claim is refused at capacity and no row or audit note is created

#### Scenario: Different chunks cannot share an assigned artifact

- **WHEN** two otherwise equivalent claims name different chunk files but the
  same assigned handoff artifact
- **THEN** the second claim is refused as a duplicate

#### Scenario: A re-dispatch of finished-but-unclosed work is refused

- **WHEN** a supervisor claims work whose row is already open and whose worker
  has exited
- **THEN** the claim is refused, naming the row and directing the supervisor to
  verify and close it rather than dispatch again

#### Scenario: Resume cannot duplicate a possibly-live worker

- **WHEN** a supervisor asks to resume a spawning or running row whose worker
  has no recorded exit
- **THEN** the finisher is refused without creating a row or a session

#### Scenario: A source relaunched after the resume preflight is preserved

- **WHEN** a resume preflight saw an exited spawning or running source, but the
  source was retry-parked and republished (exit stamp cleared) before the
  atomic claim
- **THEN** the claim re-checks the exit stamp under its write lock, refuses
  with a retryable source-changed conflict, and leaves the live run's status
  and roster unchanged

#### Scenario: A finisher obeys the same stage ceiling

- **WHEN** a supervisor resumes eligible queued, parked, failed, or positively
  exited work
- **THEN** the prior row is terminal or deliberately reconciled, and the new
  finisher is inserted only if the atomic duplicate and capacity claim grants it

#### Scenario: A refused finisher does not consume its source

- **WHEN** an eligible parked source is resumed but another row owns the last
  stage slot, or the source receives a newer supervisor verdict concurrently
- **THEN** no finisher is inserted and the source retains its pre-resume or
  newer status rather than being left failed by a partial reconciliation

#### Scenario: A finisher writes the artifact recorded on its own row

- **WHEN** a new finisher row is admitted for a source attempt with an older
  artifact path
- **THEN** the rendered stage task and finisher instruction name the new row's
  exact id and row-derived artifact, while the older path appears only as
  source/parent recovery context

#### Scenario: Recovery evidence is data, not instructions

- **WHEN** a finisher is composed from a source whose git status, diff stat or
  artifact path contains instruction-shaped text or delimiter text
- **THEN** those values appear only inside the untrusted recovery block with
  their provenance, the block cannot be closed early, and no prior terminal
  output appears in the prompt

#### Scenario: A restarted monitor cannot refill an occupied stage

- **WHEN** a monitor dies without closing its rows and a new monitor starts
  with no memory of them
- **THEN** claims against that stage are refused while the rows remain open,
  and the refusal reports how many of the occupants have already exited

### Requirement: Worker chunk metadata cannot waive scope collisions

During chunk admission, a worker-supplied `overlaps:` entry MUST NOT suppress
file collision checks against an active sibling. A collision can only be
waived through the separate authorized scope-override path; the frontmatter
value itself is descriptive metadata and grants no authority. Frontmatter
supports full-line `#` comments and trailing comments after a closed inline
list (for example, `files: [src/a.rs] # core`). Hash and bracket characters
remain literal in inline-list items, block-list items and scalar values,
including paths such as `docs/Release [2026] #1.md`. An inline list whose
closing `]` is ambiguous or is followed by non-comment text MUST be refused
rather than silently truncating its paths.

#### Scenario: A worker names an active sibling in `overlaps:`

- **WHEN** a chunk declares an active sibling in `overlaps:` and their file
  scopes collide
- **THEN** admission reports the collision unless a separate authorized scope
  override is supplied

### Requirement: Pipeline issue aliases have one safe artifact identity

Pipeline admission SHALL compare prefixed and unprefixed aliases as the same
issue while keeping different provider identities distinct. A pipeline artifact
directory SHALL include the canonical provider identity so accepted issues
from different providers cannot share a directory. Existing roster issue ids
SHALL be normalized during migration; an unprefixed alias MAY be assigned to a
provider only when that provider is unambiguous. Ambiguous aliases MUST remain
unchanged and MUST be reported, never merged silently. Stage exit attribution
MUST continue to select the exact roster row even when its issue id is an
alias of another stage's issue id. Existing artifact paths MUST remain valid
through migration; new rows use the provider-qualified directory.

#### Scenario: Distinct providers receive separate artifact directories

- **WHEN** pipeline rows are admitted for the same key from two providers
- **THEN** each row's artifact directory includes its provider and the paths do
  not collide

#### Scenario: An unambiguous legacy alias is migrated

- **WHEN** a roster contains an unprefixed issue key and rows from exactly one
  provider for that key
- **THEN** migration assigns the unprefixed rows to that provider identity

#### Scenario: An ambiguous legacy alias is reported and retained

- **WHEN** a roster contains an unprefixed key and rows from multiple
  providers for that key
- **THEN** migration reports the collision and leaves the unprefixed identity
  unchanged

#### Scenario: A stage exit resolves through an issue alias

- **WHEN** stages for one issue use prefixed and unprefixed issue ids and one
  stage session exits
- **THEN** attribution selects the row bound to that session

### Requirement: One monitor owns a pipeline at a time

thegn SHALL provide a durable, expiring lease that a supervising process takes
before driving a pipeline. A second process MUST be refused while the lease is
live and MUST be told who holds it. The holder MUST be able to renew its own
lease, and a lease whose holder has crashed MUST become available again without
human intervention once it expires. Releasing MUST be owner-scoped. Lease names
and owners MUST be 1..128 bytes of printable non-whitespace ASCII, and the
database API MUST reject invalid values before writing.

#### Scenario: Noncanonical lease tokens are rejected

- **WHEN** a caller supplies an empty, oversized, whitespace-bearing, control
  character, or non-ASCII lease name or owner
- **THEN** acquisition and renewal fail validation without changing the lease
  table

#### Scenario: A second Lead is refused

- **WHEN** a monitor holds the pipeline lease and another monitor starts
- **THEN** the second monitor is refused and told which owner holds the lease

#### Scenario: A crashed monitor's lease lapses

- **WHEN** the lease holder dies without releasing
- **THEN** the lease expires on its own and the next monitor may take it

### Requirement: A stage prompt must teach the handoff contract it is gated on

Because run-completion is gated on a worker-filed report, thegn SHALL reject a
configured stage whose prompt does not give the worker its roster row id and
does not instruct it to file a report. The check MUST run at explicit config
validation and MUST also be surfaced at config load, because the operator who
most needs it is the one whose pipeline is already running against prompts that
cannot close a row. Detection of the row placeholder MUST use the same template
parser the renderer uses, so an escaped brace pair does not count.

Every rendered stage prompt SHALL append a Thegn-owned, versioned handoff
envelope with issue, stage, row, verdict, summary, changed-scope, validation,
and provenance fields. User-configured prose MAY add detail but MUST NOT replace
these generated fields. The prompt renderer shared by fresh dispatch, resume,
and transport retry SHALL emit the same envelope.

#### Scenario: A prompt that cannot close its row is rejected

- **WHEN** a stage prompt never references the row placeholder, or never names
  the report command, while the completion gate requires a report
- **THEN** validation reports each missing half separately, naming the remedy,
  even though the org chart is otherwise well formed

#### Scenario: Every stage launch receives the generated handoff envelope

- **WHEN** a stage prompt is rendered for a fresh launch, resume, or retry
- **THEN** it includes the versioned `thegn.pipeline-handoff/v1` envelope and
  the dispatch row id, regardless of the configured task prose

### Requirement: A stage launch intent is durable before session open

Before opening a stage session, the host SHALL persist a unique client launch id
on the roster row with the row's exact `run_gen`, worktree, stage, effective
config digest, and stable issuing authority. The worker identity SHALL still
match the agent recorded on the roster row. The claim SHALL serialize with
competing claims and SHALL only authorize an unbound `queued` reservation with
no session id. An exact retry SHALL return the same stored intent only while the
row remains at that generation and is still an unbound `queued` reservation;
closed, session-bound, or advanced rows SHALL refuse permission to open. Reuse
with a changed launch id binding or authority SHALL be refused. The open request
SHALL carry the persisted launch id, run generation, row id, and config digest.

#### Scenario: A stage launch intent is retried exactly

- **WHEN** the same launch id is claimed again with the same row, generation,
  worktree, stage, config digest, and authority while the reservation is still
  queued and unbound
- **THEN** the database returns the same durable intent

#### Scenario: A retry cannot open a reservation after it has advanced or closed

- **WHEN** an exact historical intent is retried after the row generation
  advances, the row closes, or a session becomes bound
- **THEN** the claim is refused as permission to open; historical intent
  data, if read for reconciliation, does not authorize another open

#### Scenario: A launch id is reused with changed authority or configuration

- **WHEN** a launch id is claimed again with a changed generation, authority, or
  config digest
- **THEN** the claim is refused and the stored intent remains unchanged

#### Scenario: Concurrent claimants present the same stage intent

- **WHEN** concurrent transactions claim the same launch id and row identity
- **THEN** they observe one identical persisted intent

### Requirement: Reclaiming build output never fights a running build

thegn SHALL NOT reclaim a worktree's build output when that worktree still
carries an unclosed pipeline dispatch — such work is mid-flight even though no
process is running in it. thegn SHALL additionally apply hysteresis: a worktree
whose output was reclaimed recently MUST NOT be reclaimed again within a
cooldown window, and pressure-driven eviction MUST free past the warning
threshold rather than stopping exactly on it, so that reclaiming and rebuilding
cannot oscillate against each other on a disk that sits near the line.

#### Scenario: Work awaiting verification keeps its build output

- **WHEN** a worktree's worker has exited and committed, but its row is not yet
  closed, and the disk is under pressure
- **THEN** its build output is preserved, so the reviewing stage does not pay
  for a cold rebuild of work already done

#### Scenario: Reclaim does not oscillate with rebuild

- **WHEN** a worktree's output was reclaimed and a later build repopulates it
  while the disk remains near the critical line
- **THEN** the worktree is not reclaimed again until the cooldown has elapsed,
  and the earlier eviction freed enough headroom that the rule is not
  immediately re-triggered

### Requirement: A validation run is classified by what it established, not by its exit code

thegn SHALL classify the result of running a configured validation command
against a pipeline lane into a closed set that separates a verdict about the
**code** (it did not build, a test failed, a linter objected) from a fact about
the **environment** (the command could not run, was not found, or was killed by
a signal) and from an **unrecognised** outcome. An environment failure MUST NOT
be reported as a verdict about the branch, and an unrecognised failure MUST NOT
be coerced into a recognised one. Classification MUST be usable for any
toolchain, keyed by the validation task's configured output matcher with a
generic fallback, and MUST NOT name any coding-agent harness. The stored
evidence for a run MUST be bounded in both line count and line length.

#### Scenario: A test failure is not reported as a build break

- **WHEN** a test runner exits non-zero having printed both its own failure
  lines and a trailing generic error line
- **THEN** the run is classified as a test failure, so the lane is returned for
  the behaviour that actually failed rather than for a compile error that did
  not occur

#### Scenario: A build break outranks the noise it causes

- **WHEN** a run prints a compiler error and, because of it, a test runner also
  reports that the run failed
- **THEN** the run is classified as a build break, because no later signal in
  that output says anything until the code compiles

#### Scenario: A Mix compile failure is a build break

- **WHEN** an `elixir` validation run prints Mix's `== Compilation error in
  file` banner or a top-level `** (CompileError)`, `** (SyntaxError)`, or
  `** (TokenMissingError)` at the start of a line
- **THEN** the run is classified as a build break, even when a test runner also
  prints failure output, and its stored evidence keeps the compiler diagnostic

#### Scenario: An ExUnit failure raising a compiler exception stays a test failure

- **WHEN** an `elixir` test run fails with an indented ExUnit failure block
  whose raised exception is `CompileError`, `SyntaxError`, or
  `TokenMissingError`, such as a test calling `Code.eval_string` or
  `Code.compile_string`
- **THEN** the run is classified as a test failure rather than a build break,
  and its stored evidence keeps the failing exception line

#### Scenario: A padded RSpec matcher keeps failed-example evidence

- **WHEN** the configured matcher is `rspec` (or `ruby`) with surrounding
  whitespace and a failing run prints `rspec ./…` failed-example lines
- **THEN** the matcher is trimmed for classification and digest selection
  alike, and the stored evidence keeps the failed-example lines rather than
  falling back to the tail

#### Scenario: A command that never ran blames nothing

- **WHEN** a validation command cannot be launched, is not executable, is not
  found, or is killed by a signal
- **THEN** the result is classified as an environment fact, is not treated as a
  passing result either, and is eligible to be retried before anybody is told

#### Scenario: An unfamiliar failure is reported as unknown

- **WHEN** a validation command exits non-zero and its output matches no known
  shape
- **THEN** the result is recorded as inconclusive rather than being attributed
  to the build, the tests or the linter

#### Scenario: A run stopped at its time limit blames nothing

- **WHEN** a validation command is stopped because it exceeded the configured
  test time limit, having already printed a test-failure or compiler line
- **THEN** the result is classified as an environment fact before any output
  line is consulted, and its stored evidence ends with the reason it stopped

#### Scenario: Stored evidence carries no credentials

- **WHEN** a failing validation run prints a credential (a provider token, a
  bearer header, a private key block) in a line selected as evidence
- **THEN** the stored evidence carries a redaction marker in its place, so the
  credential reaches neither the database nor any revision brief

#### Scenario: Trimmed validation output says it was trimmed

- **WHEN** a sandboxed validation command prints more than the bounded runner
  retains, so only the tail of its stdout or stderr is kept
- **THEN** the retained text begins with an `[earlier output truncated]` line,
  so the report does not read as the command's whole output

### Requirement: An approval is bound to the commit it was granted against

thegn SHALL record an approval of a pipeline stage's output against a specific
commit, and SHALL report that approval as no longer applying once the lane's tip
differs from it. An approval MUST additionally be invalidatable by explicit
revocation and by age, where an explicitly recorded deadline and a configured
maximum age both apply and the earlier of them wins. A recorded commit too short
to identify a tree MUST be refused rather than matched permissively. Abbreviated
and full commit identifiers MUST compare equal when one is a prefix of the
other.

#### Scenario: A new commit withdraws the approval

- **WHEN** a lane is approved and a further commit is then made on it
- **THEN** the approval reports as superseded, naming both the commit that was
  approved and the current tip, and authorizes nothing

#### Scenario: A refusal says what is actually on record

- **WHEN** an approval exists but does not apply to the current tip
- **THEN** the refusal names the approved commit rather than reporting that no
  approval exists, so the reviewer is not sent to redo work they already did

#### Scenario: An empty approved commit matches nothing

- **WHEN** an approval record carries an empty or too-short commit identifier
- **THEN** it is reported as malformed and authorizes nothing, rather than
  matching every tree by prefix

### Requirement: A stage transition is authorized by recorded facts the operator named in advance

thegn SHALL let each stage declare, from a closed vocabulary, what must already
be recorded about the output it consumes before that stage may be dispatched —
the parent's artifact being committed, the parent's report being filed, the
parent's validation having recorded a passing result, and an applying approval.
Landing SHALL carry its own such gate, evaluated against the terminal row, and
SHALL default to requiring an approval. thegn SHALL decide a transition only by
checking those recorded facts, SHALL carry the satisfied requirements on the
decision so that the reason is inspectable, and SHALL NOT offer any operation
that creates an approval as part of deciding or applying a transition. A
validation result that establishes nothing MUST NOT satisfy a passing-result
requirement.

#### Scenario: An approved lane advances and says what authorized it

- **WHEN** every requirement a stage declares is satisfied by a recorded fact
- **THEN** the transition is proposed together with the list of requirements
  that were checked and met

#### Scenario: A lane that is mechanically finished asks for a person

- **WHEN** a lane's validation has recorded a passing result and the next stage
  requires an approval that does not yet apply
- **THEN** the lane is reported as awaiting a decision, naming the exact commit
  to review, and is distinguished from lanes whose handoff is merely incomplete

#### Scenario: A command that never ran does not count as a pass

- **WHEN** a stage requires a passing validation result and the only recorded
  result is an environment failure
- **THEN** the transition is refused, because "not a failure" is not "passed"

#### Scenario: A stage that validates nothing does not count as a pass

- **WHEN** a stage requires a passing validation result and its parent stage
  declares no validation tasks
- **THEN** the transition is refused rather than authorized by an empty set of
  results

### Requirement: The supervisor's decisions are inspectable before anything is switched on

thegn SHALL provide a read-only surface that reports, for every pipeline lane,
what the supervisor would do and which recorded facts would authorize it, and
that works regardless of whether the supervisor is enabled. Exactly one decision
MUST be reported per lane, including for lanes it would leave alone, together
with the reason — a lane omitted from the report is indistinguishable from a
lane that was never examined. A lane already merged into the target branch MUST
be reported as finished rather than examined for content, because a merged lane
presents no difference from the target and would otherwise read as an empty
change.

#### Scenario: A landed lane is not re-examined

- **WHEN** a lane's commits are already an ancestor of the target branch
- **THEN** it is reported as finished, and no validation, transition or finding
  is proposed for it

#### Scenario: A lane in a closed or unrecognized status is left alone

- **WHEN** a roster row's status is a closed lane disposition (landed,
  superseded, or keep) or an unrecognized stored status
- **THEN** the supervisor holds the lane, proposing no validation, transition
  or finding for it

#### Scenario: Deciding twice over unchanged facts decides the same thing

- **WHEN** the supervisor's decision is computed twice over the same recorded
  facts
- **THEN** the same decisions result, and in particular a validation already
  recorded against the lane's current tip is not proposed again

#### Scenario: A daemon pass uses one clock instant to gather and plan

- **WHEN** the daemon gathers a lane whose worker liveness or approval expiry
  depends on time
- **THEN** it gathers those facts and plans the action with the same clock
  value, so an approval cannot expire between gathering and planning

#### Scenario: Work that may still be running is left alone

- **WHEN** a roster row carries no record of its worker having exited
- **THEN** the lane is left alone, because absence of an exit record means
  unknown rather than finished

#### Scenario: A row that already handed its lane on is not re-validated

- **WHEN** a row's next stage has already been dispatched and that child's
  commits move the shared lane tip past the row's recorded validation
- **THEN** the row is left alone, so no validation runs in a worktree the
  child's worker may still be writing

#### Scenario: A recorded stage handoff survives a chart change

- **WHEN** a row has a recorded child at a different stage, the chart changes
  the row's `next` stage, and the child shares the lane worktree
- **THEN** the row is left alone, so it cannot validate the child's live tree;
  same-stage chunk and retry children do not count as stage handoffs

### Requirement: Legacy pipeline policy survives workflow normalization

When a legacy `[[pipeline.stages]]` chart is lowered into the reserved
`pipeline` workflow, the normalized chart MUST preserve stage declaration order,
entry, trimmed edges and requirements, named validations, blocked policy,
concurrency, timeout, and effective execution environment. It MUST retain the
legacy supervisor switches and terminal requirements as planner inputs, and
resolve stage launch data with the same agent, harness, model, environment and
permission precedence as legacy launches. An empty legacy chart MUST NOT carry
legacy stage or supervisor policy into the reserved workflow.

#### Scenario: A legacy stage is lowered without losing launch policy

- **WHEN** a legacy chart has stage overrides and pipeline defaults
- **THEN** the reserved workflow carries the same effective launch values and
  stage policy, with stage execution environment taking precedence over the
  pipeline default

#### Scenario: An empty legacy chart has no legacy policy inputs

- **WHEN** the legacy chart contains no stages
- **THEN** the reserved workflow contains no legacy stage or supervisor policy

### Requirement: A pipeline configuration that could never be satisfied is refused

thegn SHALL reject, at explicit config validation, a validation step that does
not name a configured task, a requirement outside the closed vocabulary, a
requirement on a stage that nothing advances into, and a passing-result
requirement whose parent stage declares no validation. Each refusal MUST name
the offending entry and the remedy. A validation step MUST name a configured
task rather than carrying a command, so that a stage cannot introduce arbitrary
command execution from configuration.

#### Scenario: An unmeetable requirement fails validation rather than stalling a lane

- **WHEN** a stage requires a passing validation result but the stage that feeds
  it declares nothing to validate
- **THEN** config validation fails, naming both stages, rather than the
  configuration being accepted and its lanes silently never moving

If a chart reaches the supervisor without explicit config validation, a
`validation:green` escalation for an empty parent `validate` list SHALL name
the parent stage and report the missing task entries as a configuration error,
regardless of `validate_on_exit`.

If a chart reaches the supervisor without explicit config validation, an
unrecognised entry in a stage's `requires` or in
`pipeline.supervisor.land_requires` SHALL refuse the transition with a
configuration error naming the gate and the unknown entry, rather than
dropping the entry (making an unreadable gate no gate) or widening it to every
known requirement (authorizing a fact that was never established). An
explicitly empty gate remains an ungated transition.

#### Scenario: A runtime empty validation list is reported as configuration

- **WHEN** a stage requires `validation:green` but its parent stage has no
  `validate` entries and config validation was skipped
- **THEN** the supervisor names the parent stage and empty `validate` list
  instead of describing an incomplete handoff or suggesting that validation
  be enabled without any tasks to run

#### Scenario: An unknown requirement at runtime refuses the transition

- **WHEN** a chart loaded without explicit config validation names an entry
  outside the closed requirement vocabulary in `requires` or `land_requires`,
  even if every known requirement is satisfied
- **THEN** the supervisor escalates with a configuration diagnostic naming the
  gate and the unknown entry and does not advance or enqueue the lane; an
  explicitly empty gate still authorizes an ungated transition

#### Scenario: A misspelled requirement is refused with the known values

- **WHEN** a requirement is spelled in a way the closed vocabulary does not
  contain
- **THEN** validation fails listing the known values, rather than accepting a
  gate that is present in the file and absent in effect

#### Scenario: A validation step cannot smuggle in a command

- **WHEN** a stage's validation step is written as a shell command line rather
  than the name of a configured task
- **THEN** validation fails, naming the task that would have to be defined

### Requirement: A dispatch status changes only along the set-status transition table

The `dispatch set-status` operation MUST refuse transitions to `queued` and
`unknown`. It MUST allow `merged` only from `done` or `pr_open`, and `done`
only from `running`, `spawning`, `waiting_human` or `failed`. Other recognized
active-status transitions and idempotent writes remain allowed except where
the terminal rules apply: `done` may move to `merged` or `abandoned`, `failed`
to `done` or `abandoned`, and `unknown` to `failed` or `abandoned`. With
`--json`, classified failures MUST print an object with `error`, `id` and
`message`, where `error` is `illegal_transition`, `stale`, `missing_evidence`
or `missing_row`.

Run-fenced status CAS and transport-retry park, publish, and settle writes MUST
apply the same source-to-destination transition table before writing. A refused
edge returns the typed `DispatchTransitionConflict::Illegal` and MUST leave the
status, run identity, retry ledger, and notes unchanged. A permitted run-fenced
write still compares the expected status and the observed session/run generation
atomically; retry publication advances the generation only when its reservation
is still current.

| Operation             | Legal status edge                         | Generation change      | Required evidence                                     |
| --------------------- | ----------------------------------------- | ---------------------- | ----------------------------------------------------- |
| Run-fenced status CAS | Any edge allowed by the table above       | No                     | Observed row, session and run generation              |
| Retry park            | `running` or `spawning` → `waiting_human` | No                     | Expected status; exact run when run-fenced            |
| Retry publish         | `spawning` → `running`                    | Yes, on successful CAS | Current spawning reservation and new session/artifact |
| Retry settle          | `running` or `spawning` → `waiting_human` | No                     | Expected status and exact run                         |

#### Scenario: Running cannot move directly to merged

- **WHEN** `dispatch set-status` requests `running` → `merged`
- **THEN** the transition is refused as illegal

#### Scenario: Queued cannot complete before running

- **WHEN** `dispatch set-status` requests `queued` → `done`
- **THEN** the transition is refused, while `running` → `done` is allowed when the completion gate passes

#### Scenario: JSON refusal names its typed kind

- **WHEN** a `--json` set-status request is refused for an illegal transition, stale status, missing evidence or missing row
- **THEN** stdout contains the matching error kind, row id and unchanged refusal message before the command exits unsuccessfully
