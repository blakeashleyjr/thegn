# sandbox delta

## ADDED Requirements

### Requirement: A failed copy of local changes stays visible and is retried once

When copying local commits and edits into a provider sandbox fails during
provisioning, provisioning SHALL continue, and `thegn env status` and the
Environments panel SHALL show that local changes were not copied until a copy
succeeds. The next open of that provisioned sandbox SHALL retry the copy at most
once, and only when the sandbox checkout has no changes and is on the commit and
branch it was on after provisioning. The retry SHALL re-check that condition in
the same remote command that applies the copy. A changed checkout SHALL NOT be
written to. A successful copy SHALL remove all saved state about the failure.

#### Scenario: Failed copy after a restart

- **WHEN** the copy failed during provisioning and thegn is restarted
- **THEN** `thegn env status` still reports that local changes were not copied

#### Scenario: Untouched sandbox

- **WHEN** the sandbox is opened again and its checkout is clean and unmoved
- **THEN** the copy is retried and, on success, the state is cleared

#### Scenario: Changed sandbox

- **WHEN** the sandbox checkout has changes, another commit or another branch
- **THEN** nothing is written to it, the state stays visible, and later opens do
  not retry

#### Scenario: Sandbox cannot be checked

- **WHEN** the read-only checkout check cannot run
- **THEN** nothing is written and the retry is kept for a later open
