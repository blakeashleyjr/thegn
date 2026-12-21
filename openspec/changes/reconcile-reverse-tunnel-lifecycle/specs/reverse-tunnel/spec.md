## ADDED Requirements

### Requirement: Reconcile per-worktree reverse tunnels

When the host arms reverse tunnels for a worktree, it SHALL keep at most one
requested target per sandbox port, preserving the first target in the request.
Reapplying the same request SHALL leave an unchanged tunnel running. A changed
target, connection cap, or deadline SHALL restart that tunnel with the new
settings. A port no longer requested SHALL be stopped. The host SHALL reconcile
tunnels when returning to a worktree even if its resident bridge is already
connected.

#### Scenario: Duplicate ports preserve the first requested target

- **WHEN** the embedded nix cache and a user forward request the same sandbox port
- **THEN** the first target remains selected for that port
- **AND** applying the request again does not restart that tunnel

#### Scenario: Existing bridge re-arms changed tunnel settings

- **WHEN** a worktree is selected with its resident bridge already connected
- **AND** a tunnel's target, cap, or deadline changed since it was armed
- **THEN** the reverse-tunnel supervisor restarts that tunnel with the current settings
- **AND** the existing bridge remains connected

#### Scenario: Removed tunnel port is unbound

- **WHEN** the selected worktree no longer requests a previously armed port
- **THEN** the supervisor stops that tunnel, including when the request list is empty

### Requirement: Canceled host pumps release their exec transport

Canceling a host reverse-tunnel pump SHALL cancel its independent stream writer
so the exec adapter observes end-of-stream and sends the provider close control.

#### Scenario: Pruned active tunnel closes its exec session

- **WHEN** an active host tunnel is canceled while its writer is stalled
- **THEN** the writer releases the stream
- **AND** the provider exec transport receives its close control without waiting for the write-stall deadline
