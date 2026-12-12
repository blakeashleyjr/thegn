### Requirement: Hibernation captures preserve sandbox worktree state

A hibernation capture SHALL record the worktree's commit when `HEAD` resolves,
the symbolic branch name when attached, and tracked changes relative to that
commit. For an unborn branch, capture SHALL use the empty tree as the tracked
change base, report `TG-HEAD none`, and report the symbolic branch name. A
failed tracked-change patch capture SHALL fail the capture rather than publish
a manifest that omits tracked changes.

The capture trailer SHALL list only non-empty artifacts and include each
artifact's byte count and SHA-256 digest. A branch that cannot be resolved to a
symbolic name SHALL be reported as `HEAD`.

#### Scenario: Capturing an unborn branch

- **WHEN** a worktree has no commits and contains staged or unstaged tracked
  changes
- **THEN** its capture reports `TG-HEAD none`, reports its symbolic branch name,
  and includes those changes in the patch based on the empty tree

#### Scenario: Capturing a tracked patch fails

- **WHEN** Git cannot produce the tracked-change patch
- **THEN** hibernation capture fails before publishing an artifact manifest

#### Scenario: Reporting captured artifacts

- **WHEN** a capture artifact is non-empty
- **THEN** the trailer reports its name, byte count, and SHA-256 digest
