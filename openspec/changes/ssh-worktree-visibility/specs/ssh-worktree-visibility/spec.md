## ADDED Requirements

### Requirement: SSH worktrees are visible in launch status surfaces

`thegn env status` SHALL report the SSH host, reachability, recorded remote
worktree path, and dtach/mosh-server availability for an SSH environment.
Reachability and tool availability SHALL come from a single bounded SSH probe.
`thegn fleet list` and its control report SHALL include registered SSH
worktrees with host and reachability state. These probes SHALL run off the
render loop.

#### Scenario: SSH environment status

- **WHEN** `env status` selects an SSH environment
- **THEN** it reports host, reachability, remote worktree path, dtach and
  mosh-server availability from one bounded SSH probe
- **AND** the probe looks for both tools on the shared remote PATH that pane
  launch uses, so a tool in a Homebrew directory is reported available

#### Scenario: SSH fleet rows

- **WHEN** `fleet list` reads registered SSH worktrees
- **THEN** each listed SSH worktree includes its host and reachable or
  unreachable state

#### Scenario: SSH probe timeout

- **WHEN** the SSH probe does not complete before its deadline
- **THEN** the host is reported unreachable and the command remains bounded

#### Scenario: Fleet SSH probes share one deadline

- **WHEN** a fleet report has more distinct SSH placements than its concurrent
  probe capacity
- **THEN** all scheduled batches share one six-second deadline and placements
  not started by that deadline are reported unreachable
