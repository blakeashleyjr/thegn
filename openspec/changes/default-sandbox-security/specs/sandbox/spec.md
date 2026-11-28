## ADDED Requirements

### Requirement: Safe default for a new untrusted worktree

A fresh sandbox configuration SHALL select the `sealed` profile, deny network
access, pass only `TERM` and `COLORTERM`, add no personal mounts or Git
authentication configuration, and resolve the effective floor to
`shared-kernel` with `on_floor_miss = "fail"`. The default
backend chain MUST NOT include host execution, and a missing backend MUST
refuse before a repository-influenced process starts.

#### Scenario: Required isolation is unavailable

- **WHEN** no configured backend meets the default `shared-kernel` floor
- **THEN** the launch refuses before process creation and reports the unmet
  floor

#### Scenario: Default launch has no ambient credentials or egress

- **WHEN** a new worktree launches with the default sandbox configuration
- **THEN** it has no host credential environment variables, adds no personal
  mounts, and has no network access
