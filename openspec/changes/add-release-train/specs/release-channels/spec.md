## ADDED Requirements

### Requirement: S1 records a release candidate and stops before gate

S1 SHALL run cut, bump and changelog as recorded stages, then stop visibly at
the first unavailable stage, gate. It SHALL leave the target branch and remote
untouched. `--dry-run` SHALL not write repository or release-state files.

#### Scenario: Candidate reaches the S1 boundary

- **WHEN** a train has completed its local cut, bump and changelog stages
- **THEN** the candidate commit and Git tree are recorded, gate is the next
action, and the target branch and remote refs are unchanged

### Requirement: Resume uses the saved release plan

Before Git writes, the train SHALL save the base commit and each merge commit
resolved from the supplied refs. The state SHALL also preserve the original
version, date, notes and repository identity. Resume SHALL continue only in
the recorded repository and SHALL use the saved inputs even if source refs or
notes files have since changed. An existing candidate branch SHALL be treated
as resumable only when its first-parent merge progress matches the pinned plan.

#### Scenario: Resume after inputs change

- **WHEN** the source ref moves or the original notes file is removed after a
  train has been saved
- **THEN** resume uses the recorded commits, date and notes

#### Scenario: Unrelated or interrupted branch

- **WHEN** an existing branch does not match a prefix of the pinned cut
- **THEN** the train refuses to treat it as a completed cut

### Requirement: Release file updates are isolated and validated

The bump and changelog stages SHALL require regular release files, avoid
including unrelated staged changes, and recover only release-file edits that
match the saved plan. Notes SHALL contain a supported category and at least
one non-empty bullet. The completed changelog stage SHALL contain a release
entry.

#### Scenario: Invalid notes

- **WHEN** supplied notes contain only prose or a supplied release heading
- **THEN** the changelog is not written or committed and the changelog stage
  remains pending

### Requirement: Per-tag progress is private and serialized

The train SHALL atomically persist state under the instance state directory.
Readers SHALL select a single tag filename, read bounded regular files without
following links, and verify the state tag matches the filename. Writers for
the same tag SHALL be serialized through Git mutation and persistence.

### Requirement: CLI status reports a stable state projection

`thegn release status [TAG] [--json]` SHALL print the last finished stage and
the next action; omitting TAG selects the newest saved train. The JSON form
SHALL keep a stable key set. The shared read-only `release.status` control and
MCP capability is deferred to a later slice.

### Requirement: Release configuration is opt-in for publication

The `[release]` table SHALL provide `repo`, `workflow`, `tap_repo`, `gate`,
`gate_command`, `push_hooks_path`, `tag_pattern`, `admission_environment`, and
`publish`. Missing values SHALL use documented defaults and `publish` SHALL
be false by default. `THEGN_RELEASE_PUBLISH` SHALL override the publish
setting.
