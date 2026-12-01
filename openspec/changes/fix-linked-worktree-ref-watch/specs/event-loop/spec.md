# Event loop: linked-worktree ref coverage

## ADDED Requirements

### Requirement: tolerate an absent private refs directory

The diff watcher SHALL require recursive coverage of the shared common-dir
`refs/`. When a linked worktree's private gitdir has no `refs/` directory, it
MAY publish coverage only while a non-recursive watch on that gitdir is active.
Creation or replacement of that directory MUST withdraw coverage and rebuild
recursive refs coverage before publishing a replacement claim. A real watcher
error, unreadable path, or non-directory path MUST remain fail-closed.

#### Scenario: private refs are absent during registration

- **WHEN** a linked worktree has no private gitdir `refs/` but its common gitdir
  has `refs/`
- **THEN** the watcher may publish a generation claim using the private gitdir
  parent watch

#### Scenario: private refs appear

- **WHEN** the private gitdir `refs/` directory is created
- **THEN** coverage is withdrawn, recursive refs coverage is registered, and a
  replacement claim is published before nested ref writes are relied upon

#### Scenario: shared refs cannot be watched

- **WHEN** shared common-dir `refs/` is absent or cannot be watched
- **THEN** the watcher does not publish a generation claim
