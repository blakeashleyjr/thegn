## ADDED Requirements

### Requirement: Reconcile per-worktree reverse tunnels

When the host arms reverse tunnels for a worktree, it SHALL keep at most one
requested target per sandbox port, preserving the first target in the request.
Reapplying the same request SHALL leave an unchanged tunnel running. A changed
sandbox id, resident-bridge digest, target, connection cap, or deadline SHALL restart that tunnel with the new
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

### Requirement: Reverse tunnels end with their worktree

The host SHALL run reverse tunnels only for the active worktree. Switching to
another worktree or to a terminal, closing the worktree, or destroying it SHALL
stop its tunnels, including any that an earlier connect has not started yet.
A close SHALL stop only the tunnels of the activation being closed. Before a
provider sandbox is destroyed or recycled, the host SHALL stop the worktree's
tunnels and SHALL NOT arm new ones until the teardown ends. When the provider
answers a tunnel's exec open with HTTP 404, the host SHALL stop reconnecting
that tunnel; any other failure SHALL keep the bounded reconnect.

#### Scenario: Leaving a provider worktree stops its tunnels

- **WHEN** the user switches away from, closes, or destroys a provider worktree
  with running reverse tunnels
- **THEN** its tunnel tasks are canceled and no longer reopen a provider exec

#### Scenario: Late connect does not re-arm a left worktree

- **WHEN** a worktree is left or closed while its connect is still in flight
- **THEN** that connect starts no tunnel when it finishes

#### Scenario: Terminal selected from the launch worktree

- **WHEN** thegn was launched inside a provider worktree and the user switches
  from that worktree to a terminal
- **THEN** the worktree's tunnels stop and the terminal arms none

#### Scenario: Reopened worktree outlives the old close

- **WHEN** a closed worktree is opened again before its background cleanup runs
- **THEN** that cleanup leaves the new tunnels running

#### Scenario: Teardown holds tunnels off

- **WHEN** the teardown checks admit a provider destroy or recycle
- **THEN** the worktree's tunnels are stopped before the provider call starts
- **AND** a connect during the teardown arms no tunnel

#### Scenario: Deleted sandbox ends the reconnect loop

- **WHEN** the provider answers a tunnel's exec open with HTTP 404
- **THEN** the tunnel warns once and stops
- **AND** arming the worktree again starts a new tunnel

### Requirement: Canceled host pumps release their exec transport

Canceling a host reverse-tunnel pump SHALL cancel its independent stream writer
so the exec adapter observes end-of-stream and sends the provider close control.

#### Scenario: Pruned active tunnel closes its exec session

- **WHEN** an active host tunnel is canceled while its writer is stalled
- **THEN** the writer releases the stream
- **AND** the provider exec transport receives its close control without waiting for the write-stall deadline
