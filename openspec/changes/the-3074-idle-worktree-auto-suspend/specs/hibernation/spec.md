## ADDED Requirements

### Requirement: Reversible shell suspension proves process ownership

The daemon session actor SHALL suspend and resume the same live shell through
its mailbox while retaining its PTY and process identity. It SHALL return a
typed refusal for stale identities, exited shells, and transports whose shell
and live descendants are not owned by the same process boundary.

The initial supported boundary SHALL be a direct local shell launched on
Linux. Before suspension, the daemon SHALL stop the shell process group and
verify through procfs that every live descendant remains in that group. If a
descendant is outside the group or procfs cannot establish the tree, the daemon
SHALL resume the group and refuse suspension. Wrapped transports such as SSH
and sandbox launchers SHALL be unsupported even when their local launcher has
a PID and process group.

#### Scenario: Round-trip the same shell

- **WHEN** a live direct local shell with a completely owned process tree is
  suspended and resumed by its actor
- **THEN** the same PID, session identity, PTY state, and shell state remain
  available without starting a replacement shell

#### Scenario: Refuse a shell with a descendant outside its group

- **WHEN** a local shell has a live descendant in another process group
- **THEN** suspension resumes the shell group and returns
  `UnsupportedTransport`

#### Scenario: Refuse an unsupported wrapper with a valid local process

- **WHEN** a PTY runs a wrapper transport such as SSH or a sandbox launcher
  that has a valid local PID and process group
- **THEN** suspension returns `UnsupportedTransport` without signaling it

#### Scenario: Report shell exit during transition

- **WHEN** the shell exits before or during the suspend/resume signal operation
- **THEN** the actor replies with `Exited` rather than reporting a successful
  transition or a generic signal failure
