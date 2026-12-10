## ADDED Requirements

### Requirement: Interactive rebase plans are exact and fail closed

Interactive rebase planning SHALL use successful typed observations for the
target, parent, selected range, base, and `HEAD`. Only a verified commit with
no parent may select `--root`. The ordered planned commits SHALL exactly match
the selected range and the plan's base and `HEAD`; any failed, ambiguous,
missing, extra, duplicate, reordered, or merge-containing result SHALL refuse
to start the rebase.

#### Scenario: A required planning observation fails

- **WHEN** target, parent, range, base, or `HEAD` observation fails or is
  ambiguous
- **THEN** planning returns an error, starts no rebase, and never infers
  `--root` from the failure

#### Scenario: The plan differs from the selected range

- **WHEN** the plan omits, adds, duplicates, or reorders a commit, or its base
  or `HEAD` differs from the selected operation snapshot
- **THEN** the rebase is refused before Git can consume the todo

### Requirement: Interactive rebase operations are generation fenced

One mutation transaction SHALL cover canonical repository/worktree identity
validation, target/range/`HEAD`/index/sequencer observation, todo construction
and staging, Git consumption, outcome classification, and cleanup. The
operation SHALL bind to and revalidate those exact generations before launch.
The transaction alone SHALL NOT be treated as protection against ordinary Git
or external editors that do not honor the lock.

#### Scenario: Repository state advances before launch

- **WHEN** repository identity, `HEAD`, index, or sequencer generation changes
  before Git consumes the prepared todo
- **THEN** the plan is rejected before launch and no commit is silently
  omitted or reordered

#### Scenario: State advances after Git starts but before replay

- **WHEN** an external writer changes state after Git execution begins and
  before replay starts, and the outcome cannot be classified against the
  pinned generation
- **THEN** the result is unknown with manual recovery guidance, not Done or
  Paused

#### Scenario: State advances during replay

- **WHEN** an external writer changes state after Git has started replaying
  commits and the outcome cannot be classified against the pinned generation
- **THEN** the result is unknown with manual recovery guidance, and thegn does
  not claim that replay was refused before launch

### Requirement: Git consumes immutable approved todo bytes

Each operation SHALL stage its prepared todo in a unique, exclusive,
owner-only object and make Git consume the exact approved bytes through a
stable handle or equivalent generation-bound provider capability. It SHALL
reject link, reparse, directory, and path swaps; clean up only its own object
on every outcome; and refuse placements that cannot provide these guarantees.

#### Scenario: The prepared todo path is replaced

- **WHEN** another process attempts to replace or redirect the prepared todo
  between staging and Git consumption
- **THEN** Git consumes the approved bytes through the retained safe handle,
  or the rebase fails before rewriting history

#### Scenario: The remote execution surface cannot pin bytes

- **WHEN** a remote or provider placement cannot provide exclusive,
  no-follow, generation-bound todo consumption
- **THEN** the operation refuses with an actionable diagnostic and preserves
  the repository state

### Requirement: Live todo edits preserve bytes and compare atomically

An interactive todo edit SHALL preserve all unedited bytes, comments,
formatting, line endings, and unknown commands, or refuse the edit if it
cannot round-trip them. Publication SHALL atomically compare the exact
previously-read bytes, file identity, and generation before replacement.
Parsed semantic equality SHALL NOT authorize replacement.

#### Scenario: The sequencer advances during an edit

- **WHEN** the live todo changes after it is read for editing
- **THEN** compare-and-swap fails, the newer todo remains intact, and the user
  is asked to reload

#### Scenario: A todo contains unsupported syntax or formatting

- **WHEN** the requested edit cannot preserve unknown commands, comments,
  non-UTF-8 data, or line endings
- **THEN** the edit is refused without changing the live todo

## MODIFIED Requirements

### Requirement: Rebase outcomes require readable interactive sequencer state

Interactive rebase outcome classification SHALL fail closed when a required
sequencer marker is absent or unreadable for a reported pause, when conflict
probing fails, when apply-backend rebase or `git am` state coexists, or when
the sequencer generation differs from the operation's approved generation.
An absent interactive marker SHALL NOT imply `Done` while another sequencer
owns repository state. Classification SHALL report `Unknown` with manual
recovery guidance whenever it cannot prove `Done`, `Conflict`, or `Paused`.
Thegn SHALL NOT automatically continue, skip, or abort uncertain state.

#### Scenario: A required status probe fails

- **WHEN** a sequencer marker or conflict probe cannot be read
- **THEN** classification returns `Unknown` with manual recovery guidance

#### Scenario: Another sequencer owns repository state

- **WHEN** an interactive rebase result is observed alongside apply-backend or
  `git am` state
- **THEN** classification returns `Unknown` and does not claim `Done` or
  `Paused`

#### Scenario: Successful command lacks required pause state

- **WHEN** Git exits successfully but the required sequencer state for a
  paused rebase is absent, malformed, or unreadable
- **THEN** classification returns `Unknown` instead of `Paused`

#### Scenario: Failed command does not prove a stop

- **WHEN** Git exits unsuccessfully, no conflicts are proven, and sequencer
  files do not prove an edit or break stop
- **THEN** classification returns `Unknown` with manual recovery guidance
