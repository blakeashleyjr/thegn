# Agent

## ADDED Requirements

### Requirement: Every thegn-launched agent run has a durable, bounded record

Every agent session launched by thegn SHALL receive a stable run identity
before process start and SHALL retain a durable record after its pane closes
and across daemon restart. The record SHALL link the launch source, harness,
session, owning worktree and available dispatch identity. It SHALL preserve
ordered lifecycle and user-steering events and available transcript,
command/test observations, diff, usage/cost and links, with source provenance
and explicit complete, truncated, unavailable or unsupported state. It MUST
NOT represent agent prose as proof that a command or test ran or invent
provider usage/cost data. Each event SHALL be limited to 16 KiB, and each run
SHALL retain no more than 4,096 event rows or 8 MiB of serialized event
payload, whichever is reached first; one row and 16 KiB within those limits
SHALL be reserved for an overflow marker. Transcript and diff capture SHALL
have separate bounds. Truncation SHALL be visible to readers and export. On
aggregate overflow during an active run, the system SHALL stop retaining
ordinary events and record that overflow marker while preserving launch and
final lifecycle state/exit in the run summary. Completed runs SHALL be
retained for at most 30 days and at most the 100 most recent completed runs;
active runs SHALL not be evicted.

#### Scenario: Interactive run survives pane closure and restart

- **WHEN** a thegn-launched interactive agent exits and the daemon restarts
- **THEN** its run identity and bounded record remain addressable with the
  observed lifecycle events and worktree/session links

#### Scenario: Evidence unavailable from a harness

- **WHEN** a harness does not report cost or command-level events
- **THEN** the record marks those fields unavailable or unsupported and does
  not infer values from the transcript

#### Scenario: A transcript exceeds its capture bound

- **WHEN** captured transcript text exceeds the configured record bound
- **THEN** the stored and exported transcript is bounded and marked truncated

#### Scenario: Many valid events exceed the per-run aggregate bound

- **WHEN** an active run emits more individually valid events than the
  per-run row or payload limit
- **THEN** ordinary event retention stops at the aggregate bound, one visible
  overflow marker is recorded, and launch plus final lifecycle state/exit
  remain available in the run summary

### Requirement: A run record can be explicitly exported as a redacted bundle

The user SHALL be able to export a run as a versioned, single-file archive
with a manifest and separate evidence sections. Export SHALL be explicit,
shall report the destination and redactions, and MUST omit process
environments, credential files, ignored files, and any content that cannot be
safely redacted. The archive SHALL record omissions, truncation, provenance,
and unavailable sections. Export SHALL NOT upload data or make a hosted share
link.

#### Scenario: Export a run with available evidence

- **WHEN** the user exports a recorded run
- **THEN** the archive contains its manifest and available transcript,
  timeline, command/test, diff, usage/cost and link sections with provenance

#### Scenario: Export contains sensitive or ignored content

- **WHEN** a run's evidence contains a configured secret, credential path, or
  ignored file
- **THEN** export redacts or omits that content and records the redaction or
  omission in the manifest

### Requirement: A live run can be stopped, steered or forked safely

The user SHALL be able to request stop and steer for a run that still owns its
live session, and fork for a run whose source worktree still exists at its
captured generation and can be captured. These eligible actions SHALL be
available from the palette and linked notifications. A completed run MAY
remain eligible for fork under those conditions, but SHALL NOT be eligible for
stop or steer. Stop SHALL use the host-owned process lifecycle and SHALL
report stopped only after exit is observed. Steering SHALL use an explicit
supported harness input capability; unsupported harnesses SHALL explain why
they cannot accept a live message. Before side effects, the worker SHALL
revalidate run/session ownership, worktree identity and generation, including
after steer text entry. Fork SHALL create a new worktree from the run
worktree's current HEAD plus its tracked working-tree diff and non-ignored
untracked files captured at request time, without mutating or stopping the
source run. It MUST exclude ignored files, credentials and runtime state and
MUST refuse conflicting application without changing either worktree. If a
credential path is already tracked in source HEAD, the fork SHALL be refused
before worktree creation because checkout would materialize the credential.
Snapshot capture SHALL fingerprint HEAD, index, tracked contents and eligible
untracked contents before and after reading; it SHALL retry once on change
and then refuse without publishing a fork if the source is still changing.
Delayed results SHALL be fenced by run and worktree generation.

#### Scenario: Stop reports only observed termination

- **WHEN** stop is requested for a live run
- **THEN** termination is requested through the owned process lifecycle and
  the run is reported stopped only after the process exit is observed

#### Scenario: Steer a harness without live input

- **WHEN** the user requests steering for a live run whose harness has no
  supported live-input route
- **THEN** the action explains that steering is unavailable and sends no
  input to the PTY or a later session

#### Scenario: Fork preserves current tracked work without touching source

- **WHEN** the user forks a run with tracked edits and non-ignored untracked
  files
- **THEN** the new worktree contains the captured edits, the source run is
  unchanged, and ignored files and credentials are absent

#### Scenario: Fork snapshot conflicts with the target

- **WHEN** applying the captured run state would overwrite or conflict with
  existing content
- **THEN** the fork fails and neither worktree is changed

#### Scenario: Source changes during fork snapshot capture

- **WHEN** HEAD, index, tracked contents or eligible untracked contents change
  during snapshot capture
- **THEN** capture retries once and refuses without publishing a fork if the
  second consistency check also detects a change

#### Scenario: Credential path is tracked in source HEAD

- **WHEN** a credential path would be materialized by checking out the source
  HEAD in the fork
- **THEN** the fork is refused before worktree creation and no credential
  content is materialized in the destination
