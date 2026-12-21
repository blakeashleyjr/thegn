## Requirements

### Requirement: Confirmed gone worktree rows are safely forgettable

The sidebar and `wt list` SHALL identify a local registry row whose checkout is absent and no longer registered by Git as folder gone. An existing directory without its `.git` checkout marker SHALL also be classified as a gone remnant, even if Git still lists that path. Inconclusive filesystem or Git probes SHALL preserve the row and SHALL NOT authorize forgetting.

The sidebar SHALL dim the row and show a `folder gone` badge. A single-key action SHALL forget one such row, and a project action SHALL forget all such rows owned by that repo. Forgetting SHALL atomically remove only the unchanged registry row. It SHALL NOT modify notifications, cached state, branches, checkout files, merge-queue entries, or queue audit events. Remote and provider rows SHALL never be classified as gone by a local filesystem check.

Running session reconciliation SHALL close a vanished session group while preserving its registry row for the folder-gone badge and later user action. The user SHALL receive a completion status with the actual number of removed rows, or an error status when the operation fails.

#### Scenario: Filesystem and Git confirm absence

- **WHEN** the worktree path is absent and Git confirms that it is not registered
- **THEN** the row may be forgotten

#### Scenario: A Git-listed directory has no checkout marker

- **WHEN** the path exists as a directory but its `.git` marker is absent
- **THEN** the row is classified as a gone remnant even if Git still lists it

#### Scenario: A probe is inconclusive

- **WHEN** a filesystem stat or Git worktree probe fails
- **THEN** the row is preserved

#### Scenario: A live checkout or remote placement is selected

- **WHEN** the checkout marker exists or the row is remote/provider-backed
- **THEN** the row and its registry state are preserved

#### Scenario: An observed row changes before deletion

- **WHEN** the registry identity changes while absence is being checked
- **THEN** the stale observation cannot delete the updated row
