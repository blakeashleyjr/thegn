## ADDED Requirements

### Requirement: Canonical devcontainer identity and selected-file fencing

The devcontainer identifier SHALL use the canonical repository root when it
exists, so aliases to the same repository produce the same identifier. The
identifier's hash domain SHALL NOT change, so a repository already addressed by
its canonical root keeps the identifier recorded as its volume owner. A
selected config's approval snapshot SHALL retain the Unix device/inode identity
of the config and each path component from the worktree root through its
parent. Provider preparation and later session use SHALL refuse when that
identity changes, even if replacement bytes are identical.

#### Scenario: Repository aliases share one devcontainer identifier

- **WHEN** the same repository is addressed through its real path and a symlink
  alias
- **THEN** both paths produce the same devcontainer identifier

#### Scenario: Same-content selected file replacement is refused

- **WHEN** the selected config is replaced after selection with a different
  file containing identical bytes
- **THEN** provider preparation refuses before creating its config snapshot

#### Scenario: Selected path topology changes

- **WHEN** a parent directory of the selected config is replaced after
  selection
- **THEN** provider preparation or session reuse refuses the stale identity

### Requirement: Bound provider trust closure reads

The devcontainer provider SHALL refuse a selected config larger than 1 MiB,
any referenced Dockerfile or Compose input larger than 8 MiB, or a referenced
closure whose total bytes exceed 64 MiB. It SHALL check file size before
allocating the complete contents and SHALL also enforce the limit while
reading, so a file that grows during the read cannot exceed the bound.

#### Scenario: Referenced input reaches the per-file limit

- **WHEN** a regular referenced file is exactly 8 MiB and the complete closure
  remains within 64 MiB
- **THEN** provider trust digest calculation may proceed

#### Scenario: Referenced input exceeds the per-file limit

- **WHEN** a referenced file is larger than 8 MiB
- **THEN** provider trust digest calculation fails before an unbounded read or
  provider effect

#### Scenario: Referenced closure exceeds the aggregate limit

- **WHEN** referenced files together exceed 64 MiB
- **THEN** provider trust digest calculation refuses the closure
