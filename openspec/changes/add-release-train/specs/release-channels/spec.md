## ADDED Requirements

### Requirement: The release train runs as resumable recorded stages

`thegn release train` SHALL run the stages cut, bump, changelog, gate, land,
push, tag, build-admission, notes, publish, verify and tap in that order. It
SHALL record each finished stage in a per-release state file written
atomically, and `--resume [TAG]` SHALL continue at the first unfinished
stage. Each stage SHALL check the repository before acting so finished work is
not redone. `thegn release status [TAG] [--json]` SHALL print the last
finished stage and the next action; the JSON form SHALL keep a stable key set.

#### Scenario: Killed between two stages

- **WHEN** the train stops after any stage and is run again with `--resume`
- **THEN** it continues at the first unfinished stage and no finished stage
  runs again

### Requirement: The release train lands only a gated tree

The land stage SHALL fast-forward the target branch by compare-and-swap only
when a passing gate result is recorded for exactly the release branch's
current tree, and neither the target branch nor the release branch moved
since the gate. It SHALL NOT run the gate locally.

#### Scenario: Stamp mismatch

- **WHEN** the release branch's tree differs from the gated tree, or the
  target branch moved after the gate
- **THEN** the land stage refuses and leaves the target branch unchanged

### Requirement: The release train never moves tags or force-pushes

The push and tag stages SHALL have no force path. A tag that already exists
at a different commit SHALL refuse the tag stage. Tags that do not match the
release tag pattern (alpha tags by default) SHALL be refused. Pushes SHALL run
with every `THEGN_*` variable removed from the environment and SHALL retry
only network-class failures, with bounded attempts and total wait.

#### Scenario: Existing tag at another commit

- **WHEN** `v<version>` already exists on the remote at another commit
- **THEN** the tag stage refuses and the remote tag is unchanged

#### Scenario: Dev override in the environment

- **WHEN** the caller's environment carries `THEGN_CONFIG_DIR`
- **THEN** the pre-push hook runs without any `THEGN_*` variable
