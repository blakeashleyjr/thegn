# Sandbox

## ADDED Requirements

### Requirement: Provider pull-back rejects ambiguous names and incomplete reads

Provider pull-back SHALL reject remote path components that are unsafe or
ambiguous on supported host filesystems, including Windows-invalid names,
case aliases, and canonically equivalent Unicode aliases. A file whose bytes
read do not match its listed size SHALL fail the pull-back; it MUST NOT be
silently skipped and reported as success.

#### Scenario: Aliasing remote names

- **WHEN** a provider listing contains duplicate names after case or Unicode
  normalization
- **THEN** pull-back fails before publishing any file from that listing

#### Scenario: Listed size changed before read

- **WHEN** a provider file's read size differs from its listed size
- **THEN** pull-back fails and retains its retry record

### Requirement: Provider sync admits only representable local paths

Before uploading any file, provider sync SHALL validate every local path
component against the remote path safety rules. If a component cannot be
represented safely on the provider and supported host filesystems, upload
SHALL fail with the offending local path and SHALL perform no provider writes.

#### Scenario: Unsupported local component

- **WHEN** a local worktree contains a file with a component that remote
  listings would reject, such as a Unix filename containing `\\`
- **THEN** sync upload fails with that local path before writing any file

### Requirement: Pull-back survives restarts

thegn SHALL journal every successful `data = "sync"` upload, and close or
`wt rm` in any process MUST pull back using the in-memory record or else the
journal, keeping the sandbox when the pull does not succeed.

#### Scenario: Journal survives restart

- **WHEN** the UI restarts after a sync upload
- **THEN** closing the worktree pulls back using the journal entry

#### Scenario: CLI rm pulls first

- **WHEN** `thegn wt rm` runs in a fresh process
- **THEN** it pulls back before destroying and keeps the sandbox on failure

#### Scenario: Another process is pulling

- **WHEN** a `pulling` entry is younger than 15 minutes
- **THEN** the command refuses and keeps the sandbox

#### Scenario: Unreadable or mismatched entry

- **WHEN** an entry cannot be read or its target no longer matches the env
- **THEN** the command refuses, keeps the entry and names the file

#### Scenario: Mismatched journal file beside a failed entry

- **WHEN** the journal contains a failed pull-back and a file whose name does not match its worktree
- **THEN** `env sync-retry` retries the valid failed entry, reports the rejected filename, and retains the mismatched file

#### Scenario: One unreadable entry does not block retry

- **WHEN** `thegn env sync-retry` runs and one journal file cannot be read
- **THEN** every readable failed entry is retried, the unreadable file is named
  and the command exits non-zero; `thegn doctor` lists the readable entries and
  warns about the unreadable file

#### Scenario: Journal writes do not lose a newer upload

- **WHEN** one process records a new upload while another marks the same entry
  `pulling`
- **THEN** the writes are serialized by the journal lock and the newer upload
  baseline is kept

### Requirement: Exec routes to the owning account

`sprite-exec` MUST use the Sprites env whose provider account matches the
sprite's ledger record, and MUST refuse, naming the candidates, when the owner
cannot be determined among several envs.

#### Scenario: Ambiguous account refused

- **WHEN** there is no record and more than one Sprites env
- **THEN** `sprite-exec` refuses and lists the candidates

### Requirement: Failed exec shows stderr

A Sprites one-shot exec with a non-zero exit SHALL append the last 8 KiB of
stderr, control characters removed, after the stdout.

#### Scenario: Stderr on failure

- **WHEN** a provision step exits non-zero
- **THEN** the output ends with the stderr tail; a zero exit is unchanged

### Requirement: Merge provenance

Integrate SHALL record the gated source tip and the target base, a ready land
the admitted source, and a manual land none.

#### Scenario: Provenance recorded

- **WHEN** a branch is integrated
- **THEN** the event row carries the source tip and target base

### Requirement: Remote runtime kept

Only a local placement on a Linux host SHALL probe the OCI runtime and
`/dev/kvm`; other placements keep the requested runtime.

#### Scenario: Remote runtime kept

- **WHEN** a remote placement requests `krun`
- **THEN** the requested runtime is kept without a local probe
