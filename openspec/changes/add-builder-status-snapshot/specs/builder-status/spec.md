# Builder status

## ADDED Requirements

### Requirement: A builder's state follows its heartbeat age

Each ssh builder SHALL have a state derived from the age of its last successful
poll, measured on the observing process's monotonic clock. A builder with no
successful poll is `unknown`. A builder whose last successful poll is at most
15 seconds old is `up`. A heartbeat older than 15 seconds is `stale`, and older
than 60 seconds is `down`. The state machine MUST NOT read a clock or perform
I/O, and MUST NOT compare the builder's own clock with the observer's.

#### Scenario: A quiet builder goes stale, then down

- **WHEN** a builder answered at time T and no poll has succeeded since
- **THEN** it is `up` at T + 15 s, `stale` at T + 15 s + 1 ms, and `down` at
  T + 60 s + 1 ms

#### Scenario: A builder that was never polled is unknown

- **WHEN** no poll has ever succeeded for a builder
- **THEN** its state is `unknown` and its heartbeat age is null

#### Scenario: A failed poll does not refresh the heartbeat

- **WHEN** a poll fails
- **THEN** no heartbeat is recorded and the age keeps growing

### Requirement: The status snapshot is JSON schema version 1

The builder status snapshot SHALL serialize as one JSON object with `schema`
set to `1` and a `builders` array in the order the builders were given. Each
row MUST carry `env`, `host`, `state`, `heartbeat_age_ms`, `headroom` and
`jobs`. `headroom` and `jobs` MUST hold the last successful sample, even when
the state is `stale` or `down`, and are null when no sample exists.

#### Scenario: A never-polled builder

- **WHEN** a snapshot is taken for a builder with no successful poll
- **THEN** the row has `state` `"unknown"`, and `heartbeat_age_ms`, `headroom`
  and `jobs` are null

### Requirement: Each poll reports the job queue beside the headroom sample

The headroom probe SHALL report `RUNNING` and `QUEUED` job counts read from the
SSH job runner's state directory on the builder. A job holding a run slot
counts as running; every other queued job counts as queued. A builder with no
queue reports zero for both. A probe output missing either key MUST be
rejected rather than read as an empty queue.

#### Scenario: A missing queue key is an error

- **WHEN** the probe output contains `RUNNING=` but no `QUEUED=`
- **THEN** the job-count parser returns an error

### Requirement: Builder image state follows its desired key and bake record

Each builder image record SHALL be keyed by builder, workspace and platform.
The record SHALL preserve the last successfully baked key independently from
the in-flight or failed key. Image state SHALL be derived from the desired key
and record as `unsupported`, `current`, `stale`, `baking`, `unbuilt` or
`failed`. A completion or failure SHALL affect a record only when it belongs to
the current bake attempt for that target. No desired key SHALL yield
`unsupported`. Otherwise, a matching in-flight key SHALL yield `baking`, even
when it matches the baked key. Next, a matching baked key SHALL yield `current`,
including when it also matches the failed key. Next, a matching failed key
SHALL yield `failed`. A different baked key SHALL yield `stale` only when no
matching in-flight or failed key takes precedence. Otherwise, the state SHALL
be `unbuilt`.
The lifecycle record SHALL be persisted in a process-shared SQLite store, and
its active attempt identity SHALL be persisted with the exact image key. A
completion or failure from any process SHALL update the record only while that
attempt remains active. Storage calls SHALL run outside the host event loop.
The store SHALL create a missing database file exclusively with owner-only
permissions before SQLite opens it, and SHALL verify that an existing database
is a regular file owned by the current user with a single hard link and repair
its permissions to owner-only before use. It SHALL refuse to open a store
whose parent directory is not trusted (owned by the current user and, on
platforms with Unix mode bits, not group/other writable), or whose path is a
symlink, non-regular file, foreign-owned file or a file with additional hard
links, and SHALL fail the open operation if owner-only permissions cannot be
established.

#### Scenario: Independent handles observe a started and completed bake

- **WHEN** one handle begins and completes a bake for a target
- **THEN** another handle opened on the same store observes `baking` and then
  `current` for that exact image key

#### Scenario: The store creates and reopens an owner-only database

- **WHEN** a builder image store is created in a trusted directory and later
  reopened
- **THEN** the database file is created owner-only before SQLite opens it, and
  reopening repairs an existing owner-accessible file to owner-only permissions
  before use

#### Scenario: The store refuses an unsafe or unverifiable path

- **WHEN** the store path is a symlink, a hard-linked alias, a non-regular
  file, lies in an untrusted directory, or its owner-only permissions cannot
  be established
- **THEN** opening the store fails without changing permissions on a linked
  target or using the database

#### Scenario: A failed refresh retains the last successful image key

- **WHEN** a bake of a new key fails after an earlier key succeeded
- **THEN** the record reports the new key as failed and retains the earlier
  successful key

#### Scenario: A superseded process cannot complete or fail the active attempt

- **WHEN** a second attempt starts for the same target and image key
- **THEN** completion or failure from the first attempt has no effect

#### Scenario: A desired image key changes after a successful bake with no matching attempt

- **WHEN** the successfully baked key differs from the desired key and there is
  no matching in-flight or failed key
- **THEN** the image state is `stale`

#### Scenario: An active bake takes precedence over a matching baked key

- **WHEN** the desired key matches both the in-flight and successfully baked keys
- **THEN** the image state is `baking`

#### Scenario: A matching failed attempt takes precedence over a different baked key

- **WHEN** the desired key matches the failed key and differs from the successfully baked key
- **THEN** the image state is `failed`

#### Scenario: An older bake completes after a newer attempt starts

- **WHEN** a completion arrives for a superseded bake attempt
- **THEN** it does not replace the current attempt or successfully baked key

### Requirement: Doctor reports configured builder host status (THE-2759)

`thegn doctor` SHALL report each configured `[host.*]` builder's SSH
reachability when a probe result is available, its saved heartbeat age and
headroom sample age, effective image from its resolved host binding, and saved
host checkpoint. The checkpoint SHALL be labeled separately from the effective
image so that an older checkpoint does not imply that the current image
reference was verified. Missing or unprobed values SHALL remain unknown rather
than being reported as healthy. The JSON report SHALL include the same rows in
a `builders` array.

#### Scenario: Doctor reports a provisioned builder

- **WHEN** doctor has a saved host row and an SSH reachability result
- **THEN** the row includes reachability, heartbeat age, headroom sample and
  age, effective image, and saved host checkpoint as separate facts

#### Scenario: Doctor reports a host without saved samples

- **WHEN** a configured builder has no saved host row or live reachability
  result
- **THEN** the missing facts remain unknown and are not inferred from config

### Requirement: Agents can inspect and request admission from the CLI

The CLI SHALL expose `thegn builder status [ENV]`, `thegn builder list`, and
`thegn builder admit <ENV>`, each with a `--json` form. Status and list JSON
SHALL use schema version 1 with a `builders` array of rows containing `env`,
`host`, `state`, `heartbeat_age_ms`, `headroom`, `jobs`, and `reason`. Admission
JSON SHALL contain schema version 1, `env`, `host`, `decision`, `reason`,
`headroom`, and `jobs`. A failed probe or configured floor violation SHALL
return `refuse` with a reason; existing running or queued jobs SHALL return
`queue`; an idle builder meeting its floors SHALL return `admit`. These commands
SHALL use the configured SSH transport without requiring a private key in the
worktree.

#### Scenario: An idle builder admits work

- **WHEN** `thegn builder admit <ENV> --json` probes an SSH builder whose queue
  is empty and configured resource floors are met
- **THEN** it returns decision `admit` with the headroom and job sample

#### Scenario: Existing work queues a new job

- **WHEN** `thegn builder admit <ENV> --json` probes an SSH builder with at least
  one running or queued job
- **THEN** it returns decision `queue` with the observed counts

#### Scenario: A failed probe refuses admission

- **WHEN** `thegn builder admit <ENV> --json` cannot probe the SSH builder
- **THEN** it returns decision `refuse` and a reason
