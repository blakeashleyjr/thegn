## MODIFIED Requirements

### Requirement: host.call is scope-checked and dispatched

A `host.call` request SHALL be checked against the plugin's declared `scopes`
using the capability catalog and shared control authorization lattice, and an
allowed request SHALL be dispatched through the daemon control socket. Plugin
`merge.add` SHALL be refused before dispatch, even for a plugin with the `git`
scope, until the daemon can authorize a non-forgeable plugin/session
entitlement bound to the canonical worktree and branch at the final queue
mutation. The denial audit SHALL retain the plugin id, resident session
generation when present, and the explicit worktree target when supplied.

#### Scenario: Plugin merge.add is refused without daemon-bound target authority

- **WHEN** a plugin with the `git` scope calls `merge.add` for any worktree
- **THEN** it receives a `denied` RPC error before control dispatch
- **AND** the plugin audit records its id, session generation, and supplied
  worktree target
- **AND** no worktree is added to the merge queue

#### Scenario: Plugin merge.add does not infer its target from ambient focus

- **WHEN** a plugin calls `merge.add` with an explicit worktree while the
  active worktree changes to another target
- **THEN** the call is denied before dispatch and its audit target remains the
  explicit worktree
