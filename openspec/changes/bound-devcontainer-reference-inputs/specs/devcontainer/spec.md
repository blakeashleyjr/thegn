## ADDED Requirements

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
