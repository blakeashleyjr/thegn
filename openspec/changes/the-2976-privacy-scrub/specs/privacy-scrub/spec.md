# Privacy scrub

## ADDED Requirements

### Requirement: Deterministic replacement rules

The system SHALL apply literal privacy replacements in descending source
specificity, with stable ordering for equal-length rules. Environment defaults
SHALL cover the home path, username, configured host names, and the current
worktree root. Replacement output SHALL NOT recreate a configured private
literal.

#### Scenario: Placeholder and glob rules

- **WHEN** a configured rule uses `$HOME/` or `{worktrees_dir}/*/`
- **THEN** the setting is expanded against the current environment and worktrees directory
- **AND** worktree roots and descendants are replaced before the broader home rule

#### Scenario: Boundary-aware identities

- **WHEN** a file contains a configured username or host
- **THEN** standalone account names, account paths, SSH config paths, and qualified or bare SSH targets are replaced
- **AND** substrings inside unrelated words remain unchanged

#### Scenario: Idempotent policy

- **WHEN** replacements are applied to text more than once
- **THEN** the output bytes remain unchanged after the first successful application
- **AND** a replacement policy that can recreate a private pattern is rejected without echoing that pattern

### Requirement: Worktree-scoped scrub command

The system SHALL provide `thegn scrub` with check as the default mode and an
apply mode. It SHALL only read or write regular UTF-8 text files within the
current worktree, excluding symlinks and `.git`. When a guard is configured,
only guard-reported files are candidates; otherwise tracked files are used.
Guard execution SHALL be bounded and failures SHALL be reported as errors.

#### Scenario: Confined file access

- **WHEN** a selected path traverses `..`, a symlink component, `.git`, or leaves the worktree
- **THEN** it is rejected or skipped before file contents are read or written
- **AND** binary files and symlink targets remain unchanged

### Requirement: Reviewable scrub output

Check mode SHALL report each remaining finding as `file:line` and return a
failure status when findings remain. Apply mode SHALL write atomically and
re-run the guard to report residual findings. Running apply repeatedly SHALL
not change already-scrubbed content.

#### Scenario: Dirty selected files

- **WHEN** apply encounters a dirty file without `--include-dirty`
- **THEN** it leaves the file unchanged and reports its original remaining findings

#### Scenario: Guard protocol failure

- **WHEN** the guard times out, exceeds its output cap, exits unsuccessfully without valid findings, or emits malformed finding output
- **THEN** scrub returns an error instead of reporting a clean result

### Requirement: Lane output scrubbing

Before lane commits, briefs, and reports leave the local worktree, configured
privacy rules SHALL be applied in memory without silently rewriting unrelated
user files.
