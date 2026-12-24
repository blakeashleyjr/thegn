## ADDED Requirements

### Requirement: Durable lane queue rows

The state database SHALL store lane attempts with a stable queue, issue,
attempt identity and lifecycle state. A queue insertion for an existing
`(queue, issue, attempt)` SHALL return the existing row without changing its
stored selections or creating a duplicate event. New rows SHALL store the
canonical issue spelling. Lane issue identity SHALL compare issue ids after
Unicode lowercase conversion. When a matching legacy row has a different
spelling, including uppercase spelling written by an earlier version, the
existing row and its stored spelling SHALL be preserved because the original
spelling cannot be recovered.

#### Scenario: Repeated add is idempotent

- **WHEN** the same issue is added to the same queue for the same attempt
- **THEN** both calls identify the same lane row and only the first call
  creates its queued event

#### Scenario: Padded legacy queue names remain idempotent after upgrade

- **WHEN** an existing attempt was stored under a queue name with surrounding
  whitespace and the same issue is added to its trimmed queue name
- **THEN** the existing row is returned and no duplicate attempt or queued
  event is created

#### Scenario: Unicode case variants share a lane

- **WHEN** issue ids that differ only by Unicode letter case are added to the
  same queue
- **THEN** both calls identify one lane, the newly created row keeps the
  canonical spelling from the first call, and only one queued event exists

#### Scenario: Re-adding an issue reuses its legacy uppercase row

- **GIVEN** an earlier version stored a lane issue using uppercase conversion
- **WHEN** the issue is added again using its canonical spelling
- **THEN** the existing lane is returned without a duplicate event, and its
  stored legacy spelling remains unchanged

### Requirement: Pure lane slot and queue selection policy

Core policy SHALL determine whether another lane may start from the running
count and configured slot count. It SHALL select queued rows by descending
priority and ascending row id, without depending on host I/O or database access.

#### Scenario: Resizing below current running count blocks new starts

- **WHEN** the configured slot count is reduced below the number of running
  lanes
- **THEN** the policy refuses additional starts until running work falls below
  the new capacity

### Requirement: Lane attempt transitions

Core policy SHALL allow queued attempts to become running or rejected, and
running attempts to become done, failed, or interrupted. Terminal attempts
SHALL have no outgoing transitions.

#### Scenario: Terminal attempts cannot transition

- **WHEN** an attempt is in `done`, `failed`, `rejected`, or `interrupted`
- **THEN** the policy refuses every further transition for that attempt

### Requirement: Exact-head verifier claims and results

THE-2967-S1 owns this requirement. Core SHALL persist each lane's observed
head, reviewed head, commit count, typed review verdict, verifier owner, lease
generation, deadline, result and bounded diagnostic. A verifier may claim only
a reviewed lane with commits above its base, an `ok` or `fixed` verdict, a
current head equal to the reviewed head, and a claim generation below its
maximum value. Claims SHALL select the newest eligible lane first, skipping
lanes whose claim generation is already exhausted so another eligible lane can
be claimed. Expired claims SHALL return to `reviewed`, and completion SHALL be
refused after lease expiry, owner or generation change, or head movement.
Repeated identical reviews SHALL preserve a live claim or stored result.
Diagnostics SHALL retain only error, warning, and source-location lines after
credential redaction, terminal-control stripping and shared report-text
sanitization, with bounded processing, a bounded line count, and a 16 KiB byte
ceiling.

#### Scenario: Concurrent workers cannot claim one lane twice

- **WHEN** two verifier transactions claim the same newest eligible lane
- **THEN** exactly one receives the claim and the other can only claim a different eligible lane

#### Scenario: Expired verifier lease can be recovered

- **WHEN** the lease deadline passes before the verifier completes
- **THEN** a later claim recovers the lane to `reviewed` with a new fencing generation

#### Scenario: Moved head refuses an old completion

- **WHEN** the lane head changes after a verifier claims the reviewed head
- **THEN** that verifier cannot store a result for the old head

#### Scenario: Rejected and empty lanes are skipped

- **WHEN** a lane has a rejected verdict, no verdict, or zero commits above base
- **THEN** it is not claimable

#### Scenario: Exhausted claim generation is skipped

- **WHEN** the newest eligible lane has a claim generation at its maximum value
  and an older eligible lane remains
- **THEN** a claim selects the next eligible lane and leaves the exhausted lane
  unchanged

#### Scenario: Fixed reviews are claimable and rejected reviews are not

- **WHEN** reviewed lanes have `ok`, `fixed`, `rejected`, or no verdict
- **THEN** only lanes with `ok` or `fixed` verdicts and commits above base are claimable

#### Scenario: Repeated identical review preserves verification state

- **WHEN** the same review is recorded during a live claim or after completion
- **THEN** the claim or stored result remains unchanged

### Requirement: Exact-head verifier builder admission

Lane verifier admission SHALL send the exact-commit source bound to the claimed
head SHA, the operator-configured command, the configured test scope (`none`,
`affected`, or `all`), and the `lanes` execution slice through the remote
builder contract. The command and scope SHALL come only from trusted verifier
configuration. The configured wall-clock deadline and caller cancellation
token SHALL be forwarded to the builder. Admission with a cancellation token
that is already cancelled SHALL return refused without submitting a job. A
completed builder result SHALL preserve its authoritative attempt id and exit
code; a nonzero exit SHALL fail regardless of output text. A cancelled run
whose attempt was submitted SHALL remain indeterminate and preserve its attempt
id. An unreachable builder SHALL return a typed unreachable result. A runner
that loses contact after launch SHALL remain indeterminate and SHALL NOT be
reported as an unreachable admission failure.

#### Scenario: Configured command and test scope reach the builder

- **WHEN** a claim is admitted with verifier settings and any supported test
  scope
- **THEN** the builder receives the pinned source, configured command, scope,
  `lanes` slice, and claimed head SHA unchanged

#### Scenario: Deadline and cancellation reach the builder

- **WHEN** a claim is admitted with a configured deadline and caller
  cancellation token
- **THEN** the builder receives that deadline and a token sharing the caller's
  cancellation state

#### Scenario: Cancelled admission does not submit

- **WHEN** the caller's cancellation token is already cancelled
- **THEN** admission refuses before contacting the builder

#### Scenario: Cancelled submitted attempt remains indeterminate

- **WHEN** the builder reports that a submitted verifier attempt was cancelled
- **THEN** the result is indeterminate and retains the attempt id

#### Scenario: Nonzero exit is authoritative

- **WHEN** the builder returns a nonzero exit code with output that says the
  command succeeded
- **THEN** the verifier result is failed and retains the builder job id and
  exit code

#### Scenario: Unreachable builder remains typed

- **WHEN** the builder cannot be reached during admission
- **THEN** admission returns the typed unreachable result for the lane worker
  to handle

#### Scenario: Lost contact after launch remains indeterminate

- **WHEN** the runner loses contact while the verifier job may still be running
- **THEN** admission preserves the runner attempt id and reports an indeterminate
  result rather than an unreachable builder

### Requirement: Lane queue CLI reads and writes durable rows

`thegn fleet lanes add`, `list`, and `show` SHALL read or write the durable lane
table. `list --json` and `show --json` SHALL emit one JSON document through the
CLI JSON output helper.

#### Scenario: A lane can be queued and inspected

- **WHEN** a user adds an issue and then lists or shows its returned id
- **THEN** the stored queue identity, selections, priority, and queued state
  are visible in the result, and `show ID` includes the selected model,
  reviewer, and base when set
