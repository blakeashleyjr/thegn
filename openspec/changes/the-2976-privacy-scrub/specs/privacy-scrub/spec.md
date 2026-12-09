# Privacy scrub

## Requirements

### Requirement: Deterministic replacement rules

The system SHALL apply literal privacy replacements in descending source
specificity, with stable ordering for equal-length rules. Environment defaults
SHALL cover the home path, username, configured host names, and the current
worktree root. Replacement output SHALL NOT recreate a configured private
literal.

### Requirement: Worktree-scoped scrub command

The system SHALL provide `thegn scrub` with check as the default mode and an
apply mode. It SHALL only read or write regular UTF-8 text files within the
current worktree, excluding symlinks and `.git`. When a guard is configured,
only guard-reported files are candidates; otherwise tracked files are used.
Guard execution SHALL be bounded and failures SHALL be reported as errors.

### Requirement: Reviewable scrub output

Check mode SHALL report each remaining finding as `file:line` and return a
failure status when findings remain. Apply mode SHALL write atomically and
re-run the guard to report residual findings. Running apply repeatedly SHALL
not change already-scrubbed content.

### Requirement: Lane output scrubbing

Before lane commits, briefs, and reports leave the local worktree, configured
privacy rules SHALL be applied in memory without silently rewriting unrelated
user files.
