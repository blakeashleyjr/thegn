## ADDED Requirements

### Requirement: Checkout undo and redo are recorded provenance

The system SHALL tag every checkout it runs to undo or redo a user checkout in
the reflog subject, with its direction, and the planner SHALL treat those
entries as application-owned undo or redo marks rather than user actions.

#### Scenario: Undoing past a checkout

- **GIVEN** a commit followed by `git checkout -b feat`
- **WHEN** the user undoes twice
- **THEN** the first undo checks out the previous branch and the second undo
  resets to the state before the commit, rather than checking out `feat`

#### Scenario: Redo after a checkout undo

- **GIVEN** a checkout that was just undone
- **WHEN** the user redoes
- **THEN** the planner checks out the branch the user had moved to

### Requirement: A finished rebase is one undo step

The planner SHALL treat a `rebase … (finish)` reflog entry together with every
entry down to its matching `rebase … (start)` as a single user action whose
pre-state is the entry just older than the start and whose post-state is the
finish entry. It SHALL NOT group a span that contains an application-owned
mark or whose start lies outside the reflog window read.

#### Scenario: Undoing an interactive rebase

- **GIVEN** a finished `rebase -i` that picked several commits
- **WHEN** the user undoes once
- **THEN** the branch is reset to its pre-rebase commit, and redo restores the
  rebased result

#### Scenario: Undo after an aborted rebase

- **GIVEN** a commit followed by a rebase that stopped part-way and was then
  aborted with `git rebase --abort`
- **WHEN** the user undoes once
- **THEN** the planner treats the aborted span, `rebase … (abort)` down to its
  `rebase … (start)`, as transparent and undoes the commit, rather than
  resetting the branch to a half-rebased pick

### Requirement: Rebase todo shas resolve unambiguously

Todo mutators that act on one row SHALL refuse a sha that matches more than
one row. Retagging SHALL refuse a sha prefix that matches distinct commits.
The rebase editor SHALL reorder the row under the cursor by position.

#### Scenario: A commit listed twice

- **GIVEN** a todo that lists the same commit on two rows
- **WHEN** the user moves the second row in the rebase editor
- **THEN** the second row moves and the first stays in place
